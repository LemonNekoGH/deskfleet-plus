// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Pure guest shell command builders, AF_VSOCK kwtty framing helpers, and output parsers.
use std::net::Ipv4Addr;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde_json::Value;

pub const DAEMON_BINARY_PATH: &str = "/opt/deskfleet/deskfleet-daemon";
pub const DAEMON_PID_FILE: &str = "/run/deskfleet-daemon.pid";
pub const DAEMON_ENV_FILE: &str = "/run/deskfleet-daemon.env";
pub const DAEMON_LOG_FILE: &str = "/var/log/deskfleet-daemon.log";
pub const DAEMON_DISCOVERY_PATH: &str = "/root/.deskfleet/daemon.json";
pub const DAEMON_RELEASE_ASSET: &str = "deskfleet-linux-arm64.tar.gz";
pub const KERNEL_WASM_ASSET: &str = "unkernel.wasm";
pub const KERNEL_WASM_SHA256: &str =
    "d22b3b9da315ac1ac3f4553eb3df3b9f3387d5ca4d62182189722f44e3f1085e";
pub const DISTRO_IMAGE_ASSET: &str = "debian.erofs";
pub const DISTRO_IMAGE_SHA256: &str =
    "15c80aff5089bf6cbcd82964bcecafa1bea5086aa526170bcbd4974b947cdf78";
pub const DATA_DISK_FILENAME: &str = "deskfleet-data.img";
pub const DEFAULT_UNKERNEL_RELEASE_BASE: &str =
    "https://github.com/pithings/unkernel/releases/download/v0.3.0-261208-e33fa0c";
pub const UPSTREAM_DAEMON_RELEASE_BASE: &str =
    "https://github.com/yet-another-ai/deskfleet/releases";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
}

impl ProxyConfig {
    pub fn has_any(&self) -> bool {
        self.http_proxy.as_deref().is_some_and(|s| !s.trim().is_empty())
            || self.https_proxy.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecResponseHeader {
    pub id: u64,
    pub exit_code: i32,
    pub byte_length: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonProbeOutput {
    pub alive: bool,
    pub discovery_ready: bool,
    pub next_offset: u64,
    pub log_chunk: String,
}

pub fn recommended_memory_mib(physical_memory_bytes: u64) -> u32 {
    if physical_memory_bytes >= 7 * (1 << 30) { 1024 } else { 512 }
}

pub fn recommended_cpus(physical_memory_bytes: u64) -> u32 {
    let host_cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(2);
    #[cfg(target_os = "ios")]
    {
        // On iOS TXM, each secondary Isolate reserves at least a 64 MiB dual-mapped CodeRange.
        // Cap default SMP at 2 cores (64 + 192 = 256 MiB RX) so both CodeRanges stay inside
        // StikJIT's 9-hex-digit (< 0x10_0000_0000) VA window, keep Jetsam footprint low, and
        // avoid starving the UI thread on 2P+4E iPhones.
        if physical_memory_bytes >= 6 * (1 << 30) && host_cores >= 2 {
            2
        } else {
            1
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        if physical_memory_bytes >= 6 * (1 << 30) && host_cores >= 4 {
            4
        } else if host_cores >= 2 {
            2
        } else {
            1
        }
    }
}

pub fn recommended_code_range_mib(_physical_memory_bytes: u64) -> u32 {
    // 192 MiB TXM CodeRange on iOS (768 x 256 KiB Wasm JIT slots); ignored on Android.
    192
}

pub fn upstream_daemon_release_urls(version_name: &str) -> (String, String) {
    let trimmed = version_name.trim();
    let latest = format!("{UPSTREAM_DAEMON_RELEASE_BASE}/latest/download/{DAEMON_RELEASE_ASSET}");
    if matches!(trimmed, "" | "1.0" | "0.0.0") {
        return (latest.clone(), latest);
    }
    let tag = if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    };
    (format!("{UPSTREAM_DAEMON_RELEASE_BASE}/download/{tag}/{DAEMON_RELEASE_ASSET}"), latest)
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn strip_newlines(value: &str) -> String {
    value.replace(['\r', '\n'], "")
}

pub fn is_valid_ipv4(value: &str) -> bool {
    value.parse::<Ipv4Addr>().is_ok()
}

pub fn credentials_json(machine_id: &str, team_id: &str, token: &str, origin_id: &str) -> String {
    serde_json::json!({
        "machineId": machine_id,
        "originId": origin_id,
        "teamId": team_id,
        "token": token,
    })
    .to_string()
}

fn proxy_exports(proxy: Option<&ProxyConfig>, indent: &str) -> String {
    let Some(p) = proxy.filter(|p| p.has_any()) else {
        return String::new();
    };
    let mut lines = Vec::new();
    if let Some(http) = p.http_proxy.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("{indent}export HTTP_PROXY={}", shell_quote(&strip_newlines(http))));
    }
    if let Some(https) = p.https_proxy.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("{indent}export HTTPS_PROXY={}", shell_quote(&strip_newlines(https))));
    }
    lines.push(format!("{indent}export NO_PROXY='localhost,127.0.0.1,::1,10.0.2.2'"));
    lines.push(String::new());
    lines.join("\n")
}

fn daemon_control_rpc_command(method: &str, params_json: &str, fallback_status_cli: bool) -> String {
    let q_daemon = shell_quote(DAEMON_BINARY_PATH);
    let q_disc = shell_quote(DAEMON_DISCOVERY_PATH);
    let q_method = shell_quote(method);
    let q_params = shell_quote(params_json);
    let py_script = r#"import json, os, socket, sys
disc = json.load(open(os.environ["DF_DISC"], "r", encoding="utf-8"))
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(8.0)
s.connect(disc["endpoint"])
req = (
    json.dumps({"id": 1, "method": "hello", "params": {"token": disc["token"]}}) + "\n" +
    json.dumps({"id": 2, "method": os.environ["DF_METHOD"], "params": json.loads(os.environ["DF_PARAMS"])}) + "\n"
).encode("utf-8")
s.sendall(req)
buf = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        sys.exit(1)
    buf += chunk
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        msg = json.loads(line.decode("utf-8"))
        if msg.get("id") == 1 and "error" in msg:
            sys.stderr.write(str(msg["error"]) + "\n")
            sys.exit(1)
        if msg.get("id") == 2:
            s.close()
            if "error" in msg:
                sys.stderr.write(str(msg["error"]) + "\n")
                sys.exit(1)
            print(json.dumps(msg.get("result")))
            sys.exit(0)
"#;
    let bun_script = r#"const fs = require("node:fs"), net = require("node:net");
const disc = JSON.parse(fs.readFileSync(process.env.DF_DISC, "utf8"));
const s = net.createConnection(disc.endpoint);
s.setEncoding("utf8");
let buf = "";
const timer = setTimeout(() => { s.destroy(); process.exit(1); }, 8000);
s.on("connect", () => {
  s.write(JSON.stringify({ id: 1, method: "hello", params: { token: disc.token } }) + "\n" +
          JSON.stringify({ id: 2, method: process.env.DF_METHOD, params: JSON.parse(process.env.DF_PARAMS) }) + "\n");
});
s.on("data", chunk => {
  buf += chunk;
  let nl;
  while ((nl = buf.indexOf("\n")) !== -1) {
    const msg = JSON.parse(buf.slice(0, nl));
    buf = buf.slice(nl + 1);
    if (msg.id === 1 && msg.error) { clearTimeout(timer); s.destroy(); console.error(msg.error); process.exit(1); }
    if (msg.id === 2) {
      clearTimeout(timer);
      s.destroy();
      if (msg.error) { console.error(msg.error); process.exit(1); }
      console.log(JSON.stringify(msg.result));
      process.exit(0);
    }
  }
});
s.on("error", err => { clearTimeout(timer); console.error(err.message); process.exit(1); });"#;
    let q_py = shell_quote(py_script);
    let q_bun = shell_quote(bun_script);
    let fallback = if fallback_status_cli {
        format!("HOME=/root {q_daemon} status;")
    } else {
        "exit 1".to_string()
    };
    format!(
        r#"if [ ! -x {q_daemon} ]; then exit 127; fi
if [ -s {q_disc} ]; then
  if command -v python3 >/dev/null 2>&1; then
    DF_DISC={q_disc} DF_METHOD={q_method} DF_PARAMS={q_params} python3 -c {q_py} && exit 0
  fi
  BUN_BE_BUN=1 DF_DISC={q_disc} DF_METHOD={q_method} DF_PARAMS={q_params} {q_daemon} -e {q_bun} && exit 0
fi
{fallback}"#
    )
}

pub fn status_command() -> String {
    daemon_control_rpc_command("centralStatus", "{}", true)
}

pub fn refresh_capabilities_command() -> String {
    daemon_control_rpc_command("permissionsRefresh", "{}", false)
}

pub fn prepare_enrollment_command(server_url: &str, team_id: &str) -> String {
    format!(
        "HOME=/root {} prepare-enrollment --server-url {} --team-id {}",
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(server_url),
        shell_quote(team_id),
    )
}

/// Pipes credentials JSON via base64 into stdin so tokens never appear in argv/ps.
pub fn enroll_command(server_url: &str, credentials_json: &str) -> String {
    let encoded = BASE64_STANDARD.encode(credentials_json.as_bytes());
    format!(
        "printf '%s' {} | base64 -d | HOME=/root {} enroll --server-url {}",
        shell_quote(&encoded),
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(server_url),
    )
}

pub fn node_options(proxy: Option<&ProxyConfig>) -> &'static str {
    if proxy.is_some_and(ProxyConfig::has_any) {
        "--dns-result-order=ipv4first --use-env-proxy"
    } else {
        "--dns-result-order=ipv4first"
    }
}

pub fn configure_guest_network_and_clock_command(unix_seconds: i64, dns_servers: &[String]) -> String {
    let mut resolved = Vec::new();
    for ip in std::iter::once("10.0.2.3")
        .chain(dns_servers.iter().map(String::as_str))
        .chain(["1.1.1.1", "8.8.8.8"])
    {
        let ip = ip.trim();
        if is_valid_ipv4(ip) && !resolved.iter().any(|s| s == ip) {
            resolved.push(ip.to_string());
        }
    }
    let resolv = resolved.iter().map(|ip| format!("nameserver {ip}")).collect::<Vec<_>>().join("\n");
    format!(
        r#"date -u -s '@{unix_seconds}' >/dev/null 2>&1 || true
cat <<'EOF' >/etc/resolv.conf
{resolv}
EOF
iface=$(ip -o link show 2>/dev/null | awk -F': ' '$2 != "lo" {{print $2; exit}}' | cut -d@ -f1 || true)
iface=${{iface:-eth0}}
i=1
while [ "$i" -le 15 ]; do
  ip -4 route show default 2>/dev/null | grep -q default && break
  i=$((i + 1))
  sleep 0.5
done
ip_summary=$(ip -4 -o addr show dev "$iface" 2>/dev/null | awk '{{print $4}}' | tr '\n' ' ' | sed 's/ *$//' || true)
gw_summary=$(ip -4 route show default 2>/dev/null | awk '{{print $3}}' | head -n 1 || true)
printf 'IP=%s GW=%s\n' "${{ip_summary:-none}}" "${{gw_summary:-none}}""#
    )
}

pub fn ensure_daemon_running_command(
    proxy: Option<&ProxyConfig>,
    extra_env: &[(String, String)],
) -> String {
    let mut env = vec![
        "export HOME=/root".to_string(),
        "export PATH='/root/.local/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'".to_string(),
        format!("export NODE_OPTIONS={}", shell_quote(node_options(proxy))),
    ];
    for (k, v) in extra_env {
        if !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            env.push(format!("export {k}={}", shell_quote(&strip_newlines(v))));
        }
    }
    if proxy.is_some_and(ProxyConfig::has_any) {
        env.push("export NODE_USE_ENV_PROXY=1".to_string());
        env.push(proxy_exports(proxy, "").trim_end().to_string());
    }
    let env_block = env.join("\n");
    let (q_env, q_pid, q_disc, q_daemon, q_log) = (
        shell_quote(DAEMON_ENV_FILE),
        shell_quote(DAEMON_PID_FILE),
        shell_quote(DAEMON_DISCOVERY_PATH),
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(DAEMON_LOG_FILE),
    );
    format!(
        r#"mkdir -p /run /var/log /opt/deskfleet /root/.deskfleet /root/workspace
(umask 077 && cat <<'DESKFLEET_ENV_EOF' >{q_env}.tmp
{env_block}
DESKFLEET_ENV_EOF
)
mv -f {q_env}.tmp {q_env}
. {q_env}
if [ -f {q_pid} ] && kill -0 "$(cat {q_pid} 2>/dev/null)" 2>/dev/null; then exit 0; fi
rm -f {q_disc}
nohup {q_daemon} </dev/null >>{q_log} 2>&1 &
echo $! >{q_pid}"#
    )
}

pub fn network_diagnostic_command(server_url: &str, proxy: Option<&ProxyConfig>) -> String {
    let probe_url = shell_quote(&format!("{}/api/site", server_url.trim_end_matches('/')));
    let proxy_prefix = proxy_exports(proxy, "");
    let q_log = shell_quote(DAEMON_LOG_FILE);
    format!(
        r#"echo '--- date ---'; date -u 2>&1 || true
echo '--- ip addr ---'; ip -4 -o addr show 2>&1 || true
echo '--- ip route ---'; ip -4 route show 2>&1 || true
echo '--- resolv.conf ---'; cat /etc/resolv.conf 2>/dev/null || true
echo '--- curl probe ---'
{proxy_prefix}err_out=$(curl -fsS --max-time 12 -o /dev/null -w 'PROBE_HTTP %{{http_code}}\n' {probe_url} 2>&1) || printf 'PROBE_ERR %s\n' "$err_out"
echo '--- daemon log tail ---'; tail -n 20 {q_log} 2>/dev/null || true"#
    )
}

pub fn extract_probe_error(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix("PROBE_ERR ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

pub fn daemon_log_size_command() -> String {
    let q_log = shell_quote(DAEMON_LOG_FILE);
    format!("if [ -f {q_log} ]; then wc -c <{q_log} | tr -d ' '; else echo 0; fi")
}

pub fn daemon_probe_command(log_offset: u64) -> String {
    let (q_pid, q_disc, q_log) = (
        shell_quote(DAEMON_PID_FILE),
        shell_quote(DAEMON_DISCOVERY_PATH),
        shell_quote(DAEMON_LOG_FILE),
    );
    format!(
        r#"alive=dead
if [ -f {q_pid} ]; then
  pid=$(cat {q_pid} 2>/dev/null || true)
  [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && alive=alive
fi
ready=waiting
[ -s {q_disc} ] && ready=ready
size=0
if [ -f {q_log} ]; then
  size=$(wc -c <{q_log} 2>/dev/null | tr -d ' ' || echo 0)
  case "$size" in ''|*[!0-9]*) size=0 ;; esac
fi
printf 'STATE %s %s %s\n' "$alive" "$ready" "$size"
if [ "$size" -gt {log_offset} ] 2>/dev/null && [ -f {q_log} ]; then
  tail -c +$(({log_offset} + 1)) {q_log} 2>/dev/null || true
fi"#
    )
}

pub fn parse_daemon_probe_output(output: &str) -> Option<DaemonProbeOutput> {
    let (first_line, rest) = output.split_once('\n').unwrap_or((output, ""));
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() != 4 || parts[0] != "STATE" {
        return None;
    }
    let alive = match parts[1] {
        "alive" => true,
        "dead" => false,
        _ => return None,
    };
    let discovery_ready = match parts[2] {
        "ready" => true,
        "waiting" => false,
        _ => return None,
    };
    Some(DaemonProbeOutput {
        alive,
        discovery_ready,
        next_offset: parts[3].parse().ok()?,
        log_chunk: rest.to_string(),
    })
}

pub fn daemon_log_tail_command(lines: usize) -> String {
    format!("tail -n {} {} 2>/dev/null || true", lines.max(1), shell_quote(DAEMON_LOG_FILE))
}

pub fn format_byte_count(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kib = bytes as f64 / 1024.0;
    if kib < 1024.0 {
        format!("{kib:.1} KiB")
    } else {
        format!("{:.1} MiB", kib / 1024.0)
    }
}

pub fn provision_daemon_command(
    release_url: &str,
    fallback_release_url: Option<&str>,
    version_name: &str,
    proxy: Option<&ProxyConfig>,
) -> String {
    let version_file = shell_quote("/opt/deskfleet/.version");
    let q_ver = shell_quote(version_name);
    let version_check = if matches!(version_name, "1.0" | "0.0.0") {
        "  need_download=0".to_string()
    } else {
        format!("  if [ ! -f {version_file} ] || [ \"$(cat {version_file})\" = {q_ver} ]; then need_download=0; fi")
    };
    let download_cmd = match fallback_release_url.filter(|u| !u.is_empty() && *u != release_url) {
        Some(fb) => format!(
            "curl -fsSL --retry 2 {} -o \"$tmp_archive\" || curl -fsSL --retry 2 {} -o \"$tmp_archive\"",
            shell_quote(release_url),
            shell_quote(fb),
        ),
        None => format!("curl -fsSL --retry 2 {} -o \"$tmp_archive\"", shell_quote(release_url)),
    };
    let proxy_prefix = proxy_exports(proxy, "  ");
    let (q_daemon, q_pid, q_disc) = (
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(DAEMON_PID_FILE),
        shell_quote(DAEMON_DISCOVERY_PATH),
    );
    format!(
        r#"set -eu
mkdir -p /opt/deskfleet /var/lib/deskfleet /var/log /run /root/.deskfleet /root/workspace
need_download=1
if [ -x {q_daemon} ]; then
{version_check}
fi
if [ "$need_download" -eq 1 ]; then
{proxy_prefix}  tmp_archive="/tmp/deskfleet-linux-arm64.tar.gz"
  rm -f "$tmp_archive"
  {download_cmd}
  if [ -f {q_pid} ]; then
    old_pid=$(cat {q_pid} 2>/dev/null || true)
    if [ -n "$old_pid" ] && kill -0 "$old_pid" 2>/dev/null; then
      kill "$old_pid" 2>/dev/null || true; sleep 0.5; kill -9 "$old_pid" 2>/dev/null || true
    fi
  fi
  rm -f {q_daemon} /opt/deskfleet/deskfleet-server {q_pid} {q_disc}
  tar -xzf "$tmp_archive" -C /opt/deskfleet ./deskfleet-daemon 2>/dev/null || tar -xzf "$tmp_archive" -C /opt/deskfleet
  rm -f /opt/deskfleet/deskfleet-server "$tmp_archive"
  chmod 0755 {q_daemon}
  printf '%s' {q_ver} >{version_file}
  sync >/dev/null 2>&1 || true
fi
"#
    )
}

pub fn ensure_apt_packages_command(packages: &[String], proxy: Option<&ProxyConfig>) -> Option<String> {
    let filtered: Vec<&str> = packages
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+')))
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let check_expr = filtered
        .iter()
        .map(|pkg| format!("dpkg-query -W -f='${{Status}}' {} 2>/dev/null | grep -q 'install ok installed'", shell_quote(pkg)))
        .collect::<Vec<_>>()
        .join(" && ");
    let pkg_args = filtered.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
    let proxy_prefix = proxy_exports(proxy, "");
    Some(format!(
        r#"set -eu
if {check_expr}; then exit 0; fi
{proxy_prefix}apt-get -o APT::Sandbox::User=root update
DEBIAN_FRONTEND=noninteractive apt-get -o APT::Sandbox::User=root install -y --no-install-recommends {pkg_args}
rm -rf /var/lib/apt/lists/*
sync >/dev/null 2>&1 || true"#
    ))
}

pub fn stage_guest_file_command(guest_path: &str, content: &[u8], mode_octal: u32) -> String {
    let encoded = shell_quote(&BASE64_STANDARD.encode(content));
    let q_path = shell_quote(guest_path);
    let q_parent = shell_quote(
        std::path::Path::new(guest_path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("/"),
    );
    format!(
        r#"set -eu
if [ -s {q_path} ]; then exit 0; fi
mkdir -p {q_parent}
printf '%s' {encoded} | base64 -d > {q_path}.tmp
chmod {mode_octal:04o} {q_path}.tmp
mv {q_path}.tmp {q_path}
sync >/dev/null 2>&1 || true"#
    )
}

/// Framed host -> guest exec request: `<id> <utf8_byte_length>\n<command_utf8>`.
pub fn format_exec_request(id: u64, command: &str) -> Vec<u8> {
    let body = command.as_bytes();
    let header = format!("{id} {}\n", body.len());
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

/// Guest -> host response header: `<id> <exit_code> <byte_length>`.
pub fn parse_exec_response_header(line: &str) -> Option<ExecResponseHeader> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    Some(ExecResponseHeader {
        id: parts[0].parse().ok()?,
        exit_code: parts[1].parse().ok()?,
        byte_length: parts[2].parse().ok()?,
    })
}

/// Extracts the last valid JSON object from noisy guest command output.
pub fn extract_json_object(raw_output: &str) -> Result<Value, String> {
    for line in raw_output.lines().rev().map(str::trim) {
        if line.starts_with('{')
            && line.ends_with('}')
            && let Ok(val) = serde_json::from_str::<Value>(line)
            && val.is_object()
        {
            return Ok(val);
        }
    }
    if let (Some(first), Some(last)) = (raw_output.find('{'), raw_output.rfind('}'))
        && first < last
        && let Ok(val) = serde_json::from_str::<Value>(&raw_output[first..=last])
        && val.is_object()
    {
        return Ok(val);
    }
    let preview: String = raw_output.chars().take(240).collect();
    Err(format!("Expected JSON object from guest daemon, got: {preview}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_parsers_behave_as_expected() {
        let creds = credentials_json("m1", "t1", "secret-tok-123", "o1");
        let cmd = enroll_command("https://fleet.example", &creds);
        assert!(cmd.contains("base64 -d") && !cmd.contains("secret-tok-123"));

        assert_eq!(
            upstream_daemon_release_urls("0.25.0"),
            (
                "https://github.com/yet-another-ai/deskfleet/releases/download/v0.25.0/deskfleet-linux-arm64.tar.gz".into(),
                "https://github.com/yet-another-ai/deskfleet/releases/latest/download/deskfleet-linux-arm64.tar.gz".into(),
            )
        );
        assert_eq!(format_exec_request(7, "echo hi\n"), b"7 8\necho hi\n");
        assert_eq!(
            parse_exec_response_header("7 0 12"),
            Some(ExecResponseHeader { id: 7, exit_code: 0, byte_length: 12 })
        );
        assert_eq!(parse_exec_response_header("bad"), None);

        let probe = parse_daemon_probe_output("STATE alive ready 128\nhello\n").unwrap();
        assert!(probe.alive && probe.discovery_ready && probe.next_offset == 128 && probe.log_chunk == "hello\n");
        assert_eq!(extract_json_object("warn\n{\"machineName\":\"Phone\"}\n").unwrap()["machineName"], "Phone");
        assert_eq!(format_byte_count(1536), "1.5 KiB");
        assert_eq!(recommended_memory_mib(8 * (1 << 30)), 1024);

        let net = configure_guest_network_and_clock_command(1_700_000_000, &["8.8.8.8".into(), "bad".into()]);
        assert!(net.contains("nameserver 10.0.2.3\nnameserver 8.8.8.8\nnameserver 1.1.1.1") && !net.contains("bad"));

        let proxy = ProxyConfig { http_proxy: Some("http://1.2.3.4:7890".into()), https_proxy: None };
        let run = ensure_daemon_running_command(Some(&proxy), &[("DESKFLEET_TEST".into(), "1".into())]);
        assert!(run.contains("export NODE_USE_ENV_PROXY=1") && run.contains("export DESKFLEET_TEST='1'"));

        assert!(ensure_apt_packages_command(&[], None).is_none());
        assert!(ensure_apt_packages_command(&["adb".into()], None).unwrap().contains("install -y --no-install-recommends 'adb'"));
        assert!(stage_guest_file_command("/opt/deskfleet/x.jar", b"jar", 0o644).contains("chmod 0644"));
    }
}
