// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Non-blocking POSIX/BSD socket backend for unkernel's userland NetStack (TCP, UDP, DNS).
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::os::raw::c_int;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const TCP_READ_BUF_SIZE: usize = 64 * 1024;
const UDP_READ_BUF_SIZE: usize = 65535;
const TCP_DRAIN_WATERMARK: usize = 64 * 1024;

#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_FLAGS: c_int = libc::MSG_NOSIGNAL;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_FLAGS: c_int = 0;

pub enum NetCommand {
    TcpConnect { id: u32, host: String, port: u16 },
    TcpWrite { id: u32, data: Vec<u8> },
    TcpEnd { id: u32 },
    TcpDestroy { id: u32 },
    TcpPause { id: u32, paused: bool },
    UdpOpen { id: u32, host: String, port: u16 },
    UdpSend { id: u32, data: Vec<u8> },
    UdpClose { id: u32 },
    DnsLookup { id: u32, name: String },
    Shutdown,
}

pub enum NetEvent {
    TcpConnect(u32),
    TcpData(u32, Vec<u8>),
    TcpEnd(u32),
    TcpDrain(u32, usize),
    TcpClose(u32, Option<String>),
    UdpMessage(u32, Vec<u8>),
    UdpClose(u32, Option<(String, String)>),
    DnsOk(u32, Vec<String>),
    DnsErr(u32, String, String),
}

pub struct NetRuntime {
    cmd_tx: Arc<Mutex<VecDeque<NetCommand>>>,
    event_rx: Arc<Mutex<VecDeque<NetEvent>>>,
    wake_write_fd: c_int,
    io_thread: Option<JoinHandle<()>>,
}

struct TcpState {
    fd: c_int,
    connecting: bool,
    connect_deadline: Instant,
    paused: bool,
    eof_received: bool,
    half_close_wanted: bool,
    half_closed: bool,
    write_queue: VecDeque<u8>,
    was_high_water: bool,
}

struct UdpState {
    fd: c_int,
}

impl NetRuntime {
    pub fn start(vm_wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mut fds: [c_int; 2] = [-1, -1];
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) == 0 {
                set_nonblock_cloexec(fds[0]);
                set_nonblock_cloexec(fds[1]);
            }
        }
        let wake_read_fd = fds[0];
        let wake_write_fd = fds[1];

        let cmd_tx = Arc::new(Mutex::new(VecDeque::new()));
        let event_rx = Arc::new(Mutex::new(VecDeque::new()));
        let cmd_q = Arc::clone(&cmd_tx);
        let ev_q = Arc::clone(&event_rx);

        let handle = thread::Builder::new()
            .name("deskfleet-unkernel-net".into())
            .spawn(move || {
                run_io_loop(wake_read_fd, cmd_q, ev_q, vm_wake);
                if wake_read_fd >= 0 {
                    unsafe {
                        libc::close(wake_read_fd);
                    }
                }
            })
            .expect("spawn net io thread");

        Self {
            cmd_tx,
            event_rx,
            wake_write_fd,
            io_thread: Some(handle),
        }
    }

    pub fn send(&self, cmd: NetCommand) {
        if let Ok(mut q) = self.cmd_tx.lock() {
            q.push_back(cmd);
        }
        self.wake_io();
    }

    pub fn drain_events(&self) -> Vec<NetEvent> {
        let mut out = Vec::new();
        if let Ok(mut q) = self.event_rx.lock() {
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        out
    }

    fn wake_io(&self) {
        if self.wake_write_fd >= 0 {
            let b: u8 = 1;
            unsafe {
                libc::write(self.wake_write_fd, (&b as *const u8).cast(), 1);
            }
        }
    }

    pub fn shutdown(mut self) {
        self.send(NetCommand::Shutdown);
        if let Some(h) = self.io_thread.take() {
            let _ = h.join();
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
    }
}

fn push_event(
    ev_q: &Arc<Mutex<VecDeque<NetEvent>>>,
    vm_wake: &Arc<dyn Fn() + Send + Sync>,
    ev: NetEvent,
) {
    if let Ok(mut q) = ev_q.lock() {
        q.push_back(ev);
    }
    vm_wake();
}

fn set_nonblock_cloexec(fd: c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        #[cfg(target_vendor = "apple")]
        {
            let one: c_int = 1;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const c_int).cast(),
                std::mem::size_of::<c_int>() as libc::socklen_t,
            );
        }
    }
}

fn make_sockaddr_in(ip: Ipv4Addr, port: u16) -> libc::sockaddr_in {
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(target_vendor = "apple")]
    {
        addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = port.to_be();
    addr.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    };
    addr
}

fn last_errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn errno_code_name(err: c_int) -> &'static str {
    match err {
        libc::ECONNREFUSED => "ECONNREFUSED",
        libc::ETIMEDOUT => "ETIMEDOUT",
        libc::EHOSTUNREACH => "EHOSTUNREACH",
        libc::ENETUNREACH => "ENETUNREACH",
        libc::ECONNRESET => "ECONNRESET",
        libc::EPIPE => "EPIPE",
        _ => "EIO",
    }
}

fn run_io_loop(
    wake_read_fd: c_int,
    cmd_q: Arc<Mutex<VecDeque<NetCommand>>>,
    ev_q: Arc<Mutex<VecDeque<NetEvent>>>,
    vm_wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut tcps: HashMap<u32, TcpState> = HashMap::new();
    let mut udps: HashMap<u32, UdpState> = HashMap::new();
    let mut read_buf = vec![0u8; TCP_READ_BUF_SIZE];
    let mut udp_buf = vec![0u8; UDP_READ_BUF_SIZE];

    loop {
        // 1. Process all pending commands from V8 thread.
        let mut cmds = Vec::new();
        if let Ok(mut q) = cmd_q.lock() {
            while let Some(c) = q.pop_front() {
                cmds.push(c);
            }
        }
        for cmd in cmds {
            match cmd {
                NetCommand::Shutdown => {
                    for (_, st) in tcps.drain() {
                        unsafe {
                            libc::close(st.fd);
                        }
                    }
                    for (_, st) in udps.drain() {
                        unsafe {
                            libc::close(st.fd);
                        }
                    }
                    return;
                }
                NetCommand::TcpConnect { id, host, port } => {
                    let Ok(ip) = host.parse::<Ipv4Addr>() else {
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::TcpClose(id, Some(format!("invalid IPv4 host: {host}"))),
                        );
                        continue;
                    };
                    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
                    if fd < 0 {
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::TcpClose(
                                id,
                                Some(format!("socket failed: errno {}", last_errno())),
                            ),
                        );
                        continue;
                    }
                    set_nonblock_cloexec(fd);
                    unsafe {
                        let one: c_int = 1;
                        libc::setsockopt(
                            fd,
                            libc::IPPROTO_TCP,
                            libc::TCP_NODELAY,
                            (&one as *const c_int).cast(),
                            std::mem::size_of::<c_int>() as libc::socklen_t,
                        );
                    }
                    let sa = make_sockaddr_in(ip, port);
                    let rc = unsafe {
                        libc::connect(
                            fd,
                            (&sa as *const libc::sockaddr_in).cast(),
                            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        )
                    };
                    if rc == 0 {
                        tcps.insert(
                            id,
                            TcpState {
                                fd,
                                connecting: false,
                                connect_deadline: Instant::now() + TCP_CONNECT_TIMEOUT,
                                paused: false,
                                eof_received: false,
                                half_close_wanted: false,
                                half_closed: false,
                                write_queue: VecDeque::new(),
                                was_high_water: false,
                            },
                        );
                        push_event(&ev_q, &vm_wake, NetEvent::TcpConnect(id));
                    } else {
                        let err = last_errno();
                        if err == libc::EINPROGRESS {
                            tcps.insert(
                                id,
                                TcpState {
                                    fd,
                                    connecting: true,
                                    connect_deadline: Instant::now() + TCP_CONNECT_TIMEOUT,
                                    paused: false,
                                    eof_received: false,
                                    half_close_wanted: false,
                                    half_closed: false,
                                    write_queue: VecDeque::new(),
                                    was_high_water: false,
                                },
                            );
                        } else {
                            unsafe {
                                libc::close(fd);
                            }
                            push_event(
                                &ev_q,
                                &vm_wake,
                                NetEvent::TcpClose(
                                    id,
                                    Some(format!("connect failed: {}", errno_code_name(err))),
                                ),
                            );
                        }
                    }
                }
                NetCommand::TcpWrite { id, data } => {
                    if let Some(st) = tcps.get_mut(&id) {
                        st.write_queue.extend(data);
                        if st.write_queue.len() >= TCP_DRAIN_WATERMARK {
                            st.was_high_water = true;
                        }
                        if !st.connecting {
                            if let Err(err_msg) = flush_tcp_writes(id, st, &ev_q, &vm_wake) {
                                let fd = st.fd;
                                tcps.remove(&id);
                                unsafe {
                                    libc::close(fd);
                                }
                                push_event(&ev_q, &vm_wake, NetEvent::TcpClose(id, Some(err_msg)));
                            }
                        }
                    }
                }
                NetCommand::TcpEnd { id } => {
                    if let Some(st) = tcps.get_mut(&id) {
                        st.half_close_wanted = true;
                        if !st.connecting && st.write_queue.is_empty() && !st.half_closed {
                            st.half_closed = true;
                            unsafe {
                                libc::shutdown(st.fd, libc::SHUT_WR);
                            }
                        }
                    }
                }
                NetCommand::TcpDestroy { id } => {
                    if let Some(st) = tcps.remove(&id) {
                        unsafe {
                            libc::close(st.fd);
                        }
                    }
                }
                NetCommand::TcpPause { id, paused } => {
                    if let Some(st) = tcps.get_mut(&id) {
                        st.paused = paused;
                    }
                }
                NetCommand::UdpOpen { id, host, port } => {
                    let Ok(ip) = host.parse::<Ipv4Addr>() else {
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::UdpClose(
                                id,
                                Some(("EINVAL".into(), format!("invalid IPv4: {host}"))),
                            ),
                        );
                        continue;
                    };
                    if port == 0 {
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::UdpClose(id, Some(("EINVAL".into(), "UDP port 0".into()))),
                        );
                        continue;
                    }
                    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
                    if fd < 0 {
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::UdpClose(
                                id,
                                Some(("EIO".into(), "udp socket failed".into())),
                            ),
                        );
                        continue;
                    }
                    set_nonblock_cloexec(fd);
                    let sa = make_sockaddr_in(ip, port);
                    let rc = unsafe {
                        libc::connect(
                            fd,
                            (&sa as *const libc::sockaddr_in).cast(),
                            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        )
                    };
                    if rc != 0 {
                        let err = last_errno();
                        unsafe {
                            libc::close(fd);
                        }
                        push_event(
                            &ev_q,
                            &vm_wake,
                            NetEvent::UdpClose(
                                id,
                                Some((
                                    errno_code_name(err).into(),
                                    format!("udp connect errno {err}"),
                                )),
                            ),
                        );
                        continue;
                    }
                    udps.insert(id, UdpState { fd });
                }
                NetCommand::UdpSend { id, data } => {
                    if let Some(st) = udps.get(&id) {
                        let rc = unsafe {
                            libc::send(st.fd, data.as_ptr().cast(), data.len(), SEND_FLAGS)
                        };
                        if rc < 0 {
                            let err = last_errno();
                            if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                                let fd = st.fd;
                                udps.remove(&id);
                                unsafe {
                                    libc::close(fd);
                                }
                                push_event(
                                    &ev_q,
                                    &vm_wake,
                                    NetEvent::UdpClose(
                                        id,
                                        Some((
                                            errno_code_name(err).into(),
                                            format!("udp send errno {err}"),
                                        )),
                                    ),
                                );
                            }
                        }
                    }
                }
                NetCommand::UdpClose { id } => {
                    if let Some(st) = udps.remove(&id) {
                        unsafe {
                            libc::close(st.fd);
                        }
                    }
                }
                NetCommand::DnsLookup { id, name } => {
                    let ev_q2 = Arc::clone(&ev_q);
                    let wake2 = Arc::clone(&vm_wake);
                    thread::spawn(move || {
                        let res = (name.as_str(), 0u16).to_socket_addrs();
                        match res {
                            Ok(iter) => {
                                let mut ips: Vec<String> = Vec::new();
                                for addr in iter {
                                    if let SocketAddr::V4(v4) = addr {
                                        let s = IpAddr::V4(*v4.ip()).to_string();
                                        if !ips.contains(&s) {
                                            ips.push(s);
                                        }
                                    }
                                }
                                if ips.is_empty() {
                                    push_event(
                                        &ev_q2,
                                        &wake2,
                                        NetEvent::DnsErr(
                                            id,
                                            "ENOTFOUND".into(),
                                            format!("no IPv4 records for {name}"),
                                        ),
                                    );
                                } else {
                                    push_event(&ev_q2, &wake2, NetEvent::DnsOk(id, ips));
                                }
                            }
                            Err(e) => {
                                push_event(
                                    &ev_q2,
                                    &wake2,
                                    NetEvent::DnsErr(id, "ENOTFOUND".into(), e.to_string()),
                                );
                            }
                        }
                    });
                }
            }
        }

        // 2. Build pollfd list.
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(1 + tcps.len() + udps.len());
        let mut pfd_map: Vec<(bool, u32)> = Vec::with_capacity(tcps.len() + udps.len());
        if wake_read_fd >= 0 {
            pfds.push(libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let now = Instant::now();
        let mut timed_out_tcps = Vec::new();
        for (&id, st) in &tcps {
            if st.connecting && now >= st.connect_deadline {
                timed_out_tcps.push(id);
                continue;
            }
            let mut events: i16 = 0;
            if st.connecting {
                events |= libc::POLLOUT;
            } else {
                if !st.paused && !st.eof_received {
                    events |= libc::POLLIN;
                }
                if !st.write_queue.is_empty() {
                    events |= libc::POLLOUT;
                }
            }
            pfds.push(libc::pollfd {
                fd: st.fd,
                events,
                revents: 0,
            });
            pfd_map.push((true, id));
        }
        for id in timed_out_tcps {
            if let Some(st) = tcps.remove(&id) {
                unsafe {
                    libc::close(st.fd);
                }
                push_event(
                    &ev_q,
                    &vm_wake,
                    NetEvent::TcpClose(id, Some("connect timeout".into())),
                );
            }
        }
        for (&id, st) in &udps {
            pfds.push(libc::pollfd {
                fd: st.fd,
                events: libc::POLLIN,
                revents: 0,
            });
            pfd_map.push((false, id));
        }

        let timeout_ms: c_int = if tcps.values().any(|s| s.connecting) {
            100
        } else {
            500
        };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc <= 0 {
            continue;
        }

        let mut idx = 0usize;
        if wake_read_fd >= 0 {
            if pfds[0].revents & libc::POLLIN != 0 {
                let mut drain = [0u8; 64];
                loop {
                    let n =
                        unsafe { libc::read(wake_read_fd, drain.as_mut_ptr().cast(), drain.len()) };
                    if n <= 0 {
                        break;
                    }
                }
            }
            idx = 1;
        }

        for (i, &(is_tcp, id)) in pfd_map.iter().enumerate() {
            let revents = pfds[idx + i].revents;
            if revents == 0 {
                continue;
            }
            if is_tcp {
                handle_tcp_revents(id, revents, &mut tcps, &mut read_buf, &ev_q, &vm_wake);
            } else {
                handle_udp_revents(id, revents, &mut udps, &mut udp_buf, &ev_q, &vm_wake);
            }
        }
    }
}

fn flush_tcp_writes(
    id: u32,
    st: &mut TcpState,
    ev_q: &Arc<Mutex<VecDeque<NetEvent>>>,
    vm_wake: &Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    let had_pending = !st.write_queue.is_empty();
    while !st.write_queue.is_empty() {
        let (front, _) = st.write_queue.as_slices();
        if front.is_empty() {
            st.write_queue.make_contiguous();
            continue;
        }
        let n = unsafe { libc::send(st.fd, front.as_ptr().cast(), front.len(), SEND_FLAGS) };
        if n > 0 {
            st.write_queue.drain(..n as usize);
        } else if n < 0 {
            let err = last_errno();
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                break;
            }
            return Err(format!("send failed: {}", errno_code_name(err)));
        } else {
            break;
        }
    }
    if had_pending
        && (st.write_queue.is_empty()
            || (st.was_high_water && st.write_queue.len() < TCP_DRAIN_WATERMARK / 2))
    {
        if st.write_queue.len() < TCP_DRAIN_WATERMARK / 2 {
            st.was_high_water = false;
        }
        push_event(ev_q, vm_wake, NetEvent::TcpDrain(id, st.write_queue.len()));
    }
    if st.half_close_wanted && st.write_queue.is_empty() && !st.half_closed {
        st.half_closed = true;
        unsafe {
            libc::shutdown(st.fd, libc::SHUT_WR);
        }
    }
    Ok(())
}

fn handle_tcp_revents(
    id: u32,
    revents: i16,
    tcps: &mut HashMap<u32, TcpState>,
    read_buf: &mut [u8],
    ev_q: &Arc<Mutex<VecDeque<NetEvent>>>,
    vm_wake: &Arc<dyn Fn() + Send + Sync>,
) {
    let Some(st) = tcps.get_mut(&id) else { return };
    if st.connecting {
        let mut so_err: c_int = 0;
        let mut len = std::mem::size_of::<c_int>() as libc::socklen_t;
        unsafe {
            libc::getsockopt(
                st.fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut c_int).cast(),
                &mut len,
            );
        }
        if so_err != 0 {
            let fd = st.fd;
            tcps.remove(&id);
            unsafe {
                libc::close(fd);
            }
            push_event(
                ev_q,
                vm_wake,
                NetEvent::TcpClose(
                    id,
                    Some(format!("connect failed: {}", errno_code_name(so_err))),
                ),
            );
            return;
        }
        st.connecting = false;
        push_event(ev_q, vm_wake, NetEvent::TcpConnect(id));
        if let Err(err_msg) = flush_tcp_writes(id, st, ev_q, vm_wake) {
            let fd = st.fd;
            tcps.remove(&id);
            unsafe {
                libc::close(fd);
            }
            push_event(ev_q, vm_wake, NetEvent::TcpClose(id, Some(err_msg)));
            return;
        }
        return;
    }

    if revents & libc::POLLOUT != 0 {
        if let Err(err_msg) = flush_tcp_writes(id, st, ev_q, vm_wake) {
            let fd = st.fd;
            tcps.remove(&id);
            unsafe {
                libc::close(fd);
            }
            push_event(ev_q, vm_wake, NetEvent::TcpClose(id, Some(err_msg)));
            return;
        }
    }

    if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
        && !st.paused
        && !st.eof_received
    {
        loop {
            let n = unsafe { libc::recv(st.fd, read_buf.as_mut_ptr().cast(), read_buf.len(), 0) };
            if n > 0 {
                push_event(
                    ev_q,
                    vm_wake,
                    NetEvent::TcpData(id, read_buf[..n as usize].to_vec()),
                );
            } else if n == 0 {
                st.eof_received = true;
                push_event(ev_q, vm_wake, NetEvent::TcpEnd(id));
                if st.half_closed {
                    let fd = st.fd;
                    tcps.remove(&id);
                    unsafe {
                        libc::close(fd);
                    }
                    push_event(ev_q, vm_wake, NetEvent::TcpClose(id, None));
                }
                return;
            } else {
                let err = last_errno();
                if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                    break;
                }
                let fd = st.fd;
                tcps.remove(&id);
                unsafe {
                    libc::close(fd);
                }
                push_event(
                    ev_q,
                    vm_wake,
                    NetEvent::TcpClose(id, Some(format!("recv failed: {}", errno_code_name(err)))),
                );
                return;
            }
        }
    }

    if revents & libc::POLLERR != 0 {
        if let Some(st) = tcps.remove(&id) {
            unsafe {
                libc::close(st.fd);
            }
            push_event(
                ev_q,
                vm_wake,
                NetEvent::TcpClose(id, Some("socket error".into())),
            );
        }
    }
}

fn handle_udp_revents(
    id: u32,
    revents: i16,
    udps: &mut HashMap<u32, UdpState>,
    udp_buf: &mut [u8],
    ev_q: &Arc<Mutex<VecDeque<NetEvent>>>,
    vm_wake: &Arc<dyn Fn() + Send + Sync>,
) {
    let Some(st) = udps.get(&id) else { return };
    if revents & (libc::POLLIN | libc::POLLERR) != 0 {
        loop {
            let n = unsafe { libc::recv(st.fd, udp_buf.as_mut_ptr().cast(), udp_buf.len(), 0) };
            if n >= 0 {
                push_event(
                    ev_q,
                    vm_wake,
                    NetEvent::UdpMessage(id, udp_buf[..n as usize].to_vec()),
                );
            } else {
                let err = last_errno();
                if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                    break;
                }
                let fd = st.fd;
                udps.remove(&id);
                unsafe {
                    libc::close(fd);
                }
                push_event(
                    ev_q,
                    vm_wake,
                    NetEvent::UdpClose(
                        id,
                        Some((errno_code_name(err).into(), format!("udp recv errno {err}"))),
                    ),
                );
                return;
            }
        }
    }
}
