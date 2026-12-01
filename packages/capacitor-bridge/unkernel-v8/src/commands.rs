// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Pure command builders, framed AF_VSOCK kwtty exec helpers, and output parsers shared by
// Android and iOS embedded unkernel + V8 Linux hosts.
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
    "820bc1d4e6d38f09b4e258de42278f5e02d3bb4ab694961163f8dffc9e4e9f12";
pub const DISTRO_IMAGE_ASSET: &str = "debian.erofs";
pub const DISTRO_IMAGE_SHA256: &str =
    "220c005af53267f26ab23afe540ca1ae8416463012f9ed1b7de2d19f0e055ab9";
pub const DATA_DISK_FILENAME: &str = "deskfleet-data.img";
pub const DEFAULT_UNKERNEL_RELEASE_BASE: &str =
    "https://github.com/pithings/unkernel/releases/download/v0.2.0-261128-df6d726";
pub const UPSTREAM_DAEMON_RELEASE_BASE: &str =
    "https://github.com/yet-another-ai/deskfleet/releases";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
}

impl ProxyConfig {
    pub fn has_any(&self) -> bool {
        self.http_proxy
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .https_proxy
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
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
    const GIB: u64 = 1024 * 1024 * 1024;
    if physical_memory_bytes >= 7 * GIB {
        1024
    } else {
        512
    }
}

pub fn recommended_code_range_mib(_physical_memory_bytes: u64) -> u32 {
    // 192 MiB TXM CodeRange on iOS (768 x 256 KiB Wasm JIT slots); ignored on Android.
    192
}

pub fn upstream_daemon_release_urls(version_name: &str) -> (String, String) {
    let trimmed = version_name.trim();
    let latest = format!("{UPSTREAM_DAEMON_RELEASE_BASE}/latest/download/{DAEMON_RELEASE_ASSET}");
    if trimmed.is_empty() || trimmed == "1.0" || trimmed == "0.0.0" {
        return (latest.clone(), latest);
    }
    let tag = if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    };
    let versioned = format!("{UPSTREAM_DAEMON_RELEASE_BASE}/download/{tag}/{DAEMON_RELEASE_ASSET}");
    (versioned, latest)
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn strip_newlines(value: &str) -> String {
    value.replace(['\r', '\n'], "")
}

pub fn is_valid_ipv4(value: &str) -> bool {
    let mut parts = value.split('.');
    let mut count = 0;
    for part in &mut parts {
        count += 1;
        if count > 4 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if part.parse::<u8>().is_err() {
            return false;
        }
    }
    count == 4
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

pub fn status_command() -> String {
    let q = shell_quote(DAEMON_BINARY_PATH);
    format!("if [ -x {q} ]; then HOME=/root {q} status; else exit 127; fi")
}

pub fn prepare_enrollment_command(server_url: &str, team_id: &str) -> String {
    format!(
        "HOME=/root {} prepare-enrollment --server-url {} --team-id {}",
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(server_url),
        shell_quote(team_id)
    )
}

/// Pipes credentials JSON via base64 into stdin so tokens never appear in argv/ps.
pub fn enroll_command(server_url: &str, credentials_json: &str) -> String {
    let encoded = BASE64_STANDARD.encode(credentials_json.as_bytes());
    format!(
        "printf '%s' {} | base64 -d | HOME=/root {} enroll --server-url {}",
        shell_quote(&encoded),
        shell_quote(DAEMON_BINARY_PATH),
        shell_quote(server_url)
    )
}

pub fn settings_command(args: &[String]) -> String {
    let q = shell_quote(DAEMON_BINARY_PATH);
    if args.is_empty() {
        format!("if [ -x {q} ]; then HOME=/root {q} settings; else exit 127; fi")
    } else {
        let joined = args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        format!("if [ -x {q} ]; then HOME=/root {q} settings {joined}; else exit 127; fi")
    }
}

pub fn node_options(proxy: Option<&ProxyConfig>) -> &'static str {
    if proxy.is_some_and(ProxyConfig::has_any) {
        "--dns-result-order=ipv4first --use-env-proxy"
    } else {
        "--dns-result-order=ipv4first"
    }
}

pub fn configure_guest_network_and_clock_command(
    unix_seconds: i64,
    dns_servers: &[String],
) -> String {
    let mut resolved = Vec::new();
    let candidates = std::iter::once("10.0.2.3")
        .chain(dns_servers.iter().map(String::as_str))
        .chain(["1.1.1.1", "8.8.8.8"]);
    for candidate in candidates {
        let trimmed = candidate.trim();
        if is_valid_ipv4(trimmed) && !resolved.iter().any(|s| s == trimmed) {
            resolved.push(trimmed.to_string());
        }
    }
    let resolv_lines = resolved
        .iter()
        .map(|ip| format!("nameserver {ip}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "date -u -s '@{unix_seconds}' >/dev/null 2>&1 || true\n\
cat <<'EOF' >/etc/resolv.conf\n\
{resolv_lines}\n\
EOF\n\
iface=$(ip -o link show 2>/dev/null | awk -F': ' '$2 != \"lo\" {{print $2; exit}}' | cut -d@ -f1 || true)\n\
iface=${{iface:-eth0}}\n\
i=1\n\
while [ \"$i\" -le 15 ]; do\n\
  if ip -4 route show default 2>/dev/null | grep -q default; then\n\
    break\n\
  fi\n\
  i=$((i + 1))\n\
  sleep 0.5\n\
done\n\
ip_summary=$(ip -4 -o addr show dev \"$iface\" 2>/dev/null | awk '{{print $4}}' | tr '\\n' ' ' | sed 's/ *$//' || true)\n\
gw_summary=$(ip -4 route show default 2>/dev/null | awk '{{print $3}}' | head -n 1 || true)\n\
printf 'IP=%s GW=%s\\n' \"${{ip_summary:-none}}\" \"${{gw_summary:-none}}\""
    )
}

fn proxy_export_lines(proxy: Option<&ProxyConfig>, indent: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(p) = proxy
        && p.has_any()
    {
        if let Some(http) = p.http_proxy.as_deref().filter(|s| !s.is_empty()) {
            lines.push(format!(
                "{indent}export HTTP_PROXY={}",
                shell_quote(&strip_newlines(http))
            ));
        }
        if let Some(https) = p.https_proxy.as_deref().filter(|s| !s.is_empty()) {
            lines.push(format!(
                "{indent}export HTTPS_PROXY={}",
                shell_quote(&strip_newlines(https))
            ));
        }
        lines.push(format!(
            "{indent}export NO_PROXY='localhost,127.0.0.1,::1,10.0.2.2'"
        ));
    }
    lines
}

pub fn ensure_daemon_running_command(
    proxy: Option<&ProxyConfig>,
    extra_env: &[(String, String)],
) -> String {
    let mut env_lines = vec![
        "export HOME=/root".to_string(),
        "export PATH='/root/.local/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'".to_string(),
        format!("export NODE_OPTIONS={}", shell_quote(node_options(proxy))),
    ];
    for (key, value) in extra_env {
        let valid_key =
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if valid_key {
            env_lines.push(format!(
                "export {key}={}",
                shell_quote(&strip_newlines(value))
            ));
        }
    }
    if proxy.is_some_and(ProxyConfig::has_any) {
        env_lines.push("export NODE_USE_ENV_PROXY=1".to_string());
        env_lines.extend(proxy_export_lines(proxy, ""));
    }
    let env_block = env_lines.join("\n");
    let q_env = shell_quote(DAEMON_ENV_FILE);
    let q_pid = shell_quote(DAEMON_PID_FILE);
    let q_disc = shell_quote(DAEMON_DISCOVERY_PATH);
    let q_daemon = shell_quote(DAEMON_BINARY_PATH);
    let q_log = shell_quote(DAEMON_LOG_FILE);
    format!(
        "mkdir -p /run /var/log /opt/deskfleet /root/.deskfleet /root/workspace\n\
cat <<'DESKFLEET_ENV_EOF' >{q_env}\n\
{env_block}\n\
DESKFLEET_ENV_EOF\n\
chmod 0600 {q_env}\n\
. {q_env}\n\
if [ -f {q_pid} ] && kill -0 \"$(cat {q_pid} 2>/dev/null)\" 2>/dev/null; then\n\
  exit 0\n\
fi\n\
rm -f {q_disc}\n\
nohup {q_daemon} </dev/null >>{q_log} 2>&1 &\n\
echo $! >{q_pid}"
    )
}

pub fn network_diagnostic_command(server_url: &str, proxy: Option<&ProxyConfig>) -> String {
    let base = server_url.strip_suffix('/').unwrap_or(server_url);
    let probe_url = format!("{base}/api/site");
    let proxy_lines = proxy_export_lines(proxy, "");
    let proxy_prefix = if proxy_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", proxy_lines.join("\n"))
    };
    format!(
        "echo '--- date ---'\n\
date -u 2>&1 || true\n\
echo '--- ip addr ---'\n\
ip -4 -o addr show 2>&1 || true\n\
echo '--- ip route ---'\n\
ip -4 route show 2>&1 || true\n\
echo '--- resolv.conf ---'\n\
cat /etc/resolv.conf 2>/dev/null || true\n\
echo '--- curl probe ---'\n\
{proxy_prefix}err_out=$(curl -fsS --max-time 12 -o /dev/null -w 'PROBE_HTTP %{{http_code}}\\n' {} 2>&1) || printf 'PROBE_ERR %s\\n' \"$err_out\"\n\
echo '--- daemon log tail ---'\n\
tail -n 20 {} 2>/dev/null || true",
        shell_quote(&probe_url),
        shell_quote(DAEMON_LOG_FILE)
    )
}

pub fn extract_probe_error(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("PROBE_ERR ") {
            let detail = rest.trim();
            if !detail.is_empty() {
                return Some(detail.to_string());
            }
        }
    }
    None
}

pub fn daemon_log_size_command() -> String {
    let q_log = shell_quote(DAEMON_LOG_FILE);
    format!("if [ -f {q_log} ]; then wc -c <{q_log} | tr -d ' '; else echo 0; fi")
}

pub fn daemon_probe_command(log_offset: u64) -> String {
    let q_pid = shell_quote(DAEMON_PID_FILE);
    let q_disc = shell_quote(DAEMON_DISCOVERY_PATH);
    let q_log = shell_quote(DAEMON_LOG_FILE);
    format!(
        "alive=dead\n\
if [ -f {q_pid} ]; then\n\
  pid=$(cat {q_pid} 2>/dev/null || true)\n\
  if [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null; then\n\
    alive=alive\n\
  fi\n\
fi\n\
ready=waiting\n\
if [ -s {q_disc} ]; then\n\
  ready=ready\n\
fi\n\
size=0\n\
if [ -f {q_log} ]; then\n\
  size=$(wc -c <{q_log} 2>/dev/null | tr -d ' ' || echo 0)\n\
  case \"$size\" in ''|*[!0-9]*) size=0 ;; esac\n\
fi\n\
printf 'STATE %s %s %s\\n' \"$alive\" \"$ready\" \"$size\"\n\
if [ \"$size\" -gt {log_offset} ] 2>/dev/null && [ -f {q_log} ]; then\n\
  tail -c +$(({log_offset} + 1)) {q_log} 2>/dev/null || true\n\
fi"
    )
}

pub fn parse_daemon_probe_output(output: &str) -> Option<DaemonProbeOutput> {
    let (first_line, rest) = match output.find('\n') {
        Some(idx) => (&output[..idx], &output[idx + 1..]),
        None => (output, ""),
    };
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
    let next_offset = parts[3].parse::<u64>().ok()?;
    Some(DaemonProbeOutput {
        alive,
        discovery_ready,
        next_offset,
        log_chunk: rest.to_string(),
    })
}

pub fn daemon_log_tail_command(lines: usize) -> String {
    format!(
        "tail -n {} {} 2>/dev/null || true",
        lines.max(1),
        shell_quote(DAEMON_LOG_FILE)
    )
}

pub fn format_byte_count(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kib = bytes as f64 / 1024.0;
    if kib < 1024.0 {
        return format!("{kib:.1} KiB");
    }
    format!("{:.1} MiB", kib / 1024.0)
}

pub fn provision_daemon_command(
    release_url: &str,
    fallback_release_url: Option<&str>,
    version_name: &str,
    proxy: Option<&ProxyConfig>,
) -> String {
    let proxy_lines = proxy_export_lines(proxy, "  ");
    let version_file = "/opt/deskfleet/.version";
    let skip_version_mismatch = version_name == "1.0" || version_name == "0.0.0";
    let version_check_lines = if skip_version_mismatch {
        vec!["  need_download=0".to_string()]
    } else {
        vec![
            format!(
                "  if [ ! -f {} ] || [ \"$(cat {})\" = {} ]; then",
                shell_quote(version_file),
                shell_quote(version_file),
                shell_quote(version_name)
            ),
            "    need_download=0".to_string(),
            "  fi".to_string(),
        ]
    };

    let q_daemon = shell_quote(DAEMON_BINARY_PATH);
    let q_pid = shell_quote(DAEMON_PID_FILE);
    let q_disc = shell_quote(DAEMON_DISCOVERY_PATH);
    let fallback = fallback_release_url.filter(|u| !u.is_empty() && *u != release_url);
    let download_cmd = match fallback {
        Some(fb) => format!(
            "curl -fsSL --retry 2 {} -o \"$tmp_archive\" || curl -fsSL --retry 2 {} -o \"$tmp_archive\"",
            shell_quote(release_url),
            shell_quote(fb)
        ),
        None => format!(
            "curl -fsSL --retry 2 {} -o \"$tmp_archive\"",
            shell_quote(release_url)
        ),
    };

    let mut lines = vec![
        "set -eu".to_string(),
        "mkdir -p /opt/deskfleet /var/lib/deskfleet /var/log /run /root/.deskfleet /root/workspace"
            .to_string(),
        "need_download=1".to_string(),
        format!("if [ -x {q_daemon} ]; then"),
    ];
    lines.extend(version_check_lines);
    lines.push("fi".to_string());
    lines.push("if [ \"$need_download\" -eq 1 ]; then".to_string());
    lines.extend(proxy_lines);
    lines.extend([
        "  tmp_archive=\"/tmp/deskfleet-linux-arm64.tar.gz\"".to_string(),
        "  rm -f \"$tmp_archive\"".to_string(),
        format!("  {download_cmd}"),
        format!("  if [ -f {q_pid} ]; then"),
        format!("    old_pid=$(cat {q_pid} 2>/dev/null || true)"),
        "    if [ -n \"$old_pid\" ] && kill -0 \"$old_pid\" 2>/dev/null; then".to_string(),
        "      kill \"$old_pid\" 2>/dev/null || true".to_string(),
        "      sleep 0.5".to_string(),
        "      kill -9 \"$old_pid\" 2>/dev/null || true".to_string(),
        "    fi".to_string(),
        "  fi".to_string(),
        format!("  rm -f {q_daemon} /opt/deskfleet/deskfleet-server {q_pid} {q_disc}"),
        "  tar -xzf \"$tmp_archive\" -C /opt/deskfleet ./deskfleet-daemon 2>/dev/null || tar -xzf \"$tmp_archive\" -C /opt/deskfleet".to_string(),
        "  rm -f /opt/deskfleet/deskfleet-server \"$tmp_archive\"".to_string(),
        format!("  chmod 0755 {q_daemon}"),
        format!(
            "  printf '%s' {} >{}",
            shell_quote(version_name),
            shell_quote(version_file)
        ),
        "  sync >/dev/null 2>&1 || true".to_string(),
        "fi".to_string(),
        String::new(),
    ]);
    lines.join("\n")
}

/// Ensures optional Debian packages (such as `adb` on Android) are installed once into the
/// persistent overlay. Skips apt-get entirely when every check binary is already present.
pub fn ensure_apt_packages_command(
    packages: &[String],
    proxy: Option<&ProxyConfig>,
) -> Option<String> {
    let filtered: Vec<&str> = packages
        .iter()
        .map(String::as_str)
        .filter(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
        })
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let check_expr = filtered
        .iter()
        .map(|pkg| {
            format!(
                "dpkg-query -W -f='${{Status}}' {} 2>/dev/null | grep -q 'install ok installed'",
                shell_quote(pkg)
            )
        })
        .collect::<Vec<_>>()
        .join(" && ");
    let pkg_args = filtered
        .iter()
        .map(|p| shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    let proxy_lines = proxy_export_lines(proxy, "");
    let proxy_prefix = if proxy_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", proxy_lines.join("\n"))
    };
    Some(format!(
        "set -eu\n\
if {check_expr}; then\n\
  exit 0\n\
fi\n\
{proxy_prefix}apt-get -o APT::Sandbox::User=root update\n\
DEBIAN_FRONTEND=noninteractive apt-get -o APT::Sandbox::User=root install -y --no-install-recommends {pkg_args}\n\
rm -rf /var/lib/apt/lists/*\n\
sync >/dev/null 2>&1 || true"
    ))
}

/// Writes a small host-provided asset (e.g. `scrcpy-server.jar`) into the guest if absent.
pub fn stage_guest_file_command(guest_path: &str, content: &[u8], mode_octal: u32) -> String {
    let encoded = BASE64_STANDARD.encode(content);
    let q_path = shell_quote(guest_path);
    let parent = std::path::Path::new(guest_path)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("/");
    let q_parent = shell_quote(parent);
    format!(
        "set -eu\n\
if [ -s {q_path} ]; then exit 0; fi\n\
mkdir -p {q_parent}\n\
printf '%s' {} | base64 -d > {q_path}.tmp\n\
chmod {mode_octal:04o} {q_path}.tmp\n\
mv {q_path}.tmp {q_path}\n\
sync >/dev/null 2>&1 || true",
        shell_quote(&encoded)
    )
}

/// Formats a framed host -> guest exec request: `<id> <utf8_byte_length>\n<command_utf8>`.
pub fn format_exec_request(id: u64, command: &str) -> Vec<u8> {
    let body = command.as_bytes();
    let header = format!("{id} {}\n", body.len());
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

/// Parses a guest -> host response header line `<id> <exit_code> <byte_length>`.
pub fn parse_exec_response_header(line: &str) -> Option<ExecResponseHeader> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    let id = parts[0].parse::<u64>().ok()?;
    let exit_code = parts[1].parse::<i32>().ok()?;
    let byte_length = parts[2].parse::<usize>().ok()?;
    Some(ExecResponseHeader {
        id,
        exit_code,
        byte_length,
    })
}

/// Extracts the last valid JSON object from noisy guest command output.
pub fn extract_json_object(raw_output: &str) -> Result<Value, String> {
    for raw_line in raw_output.lines().rev() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val.is_object()
        {
            return Ok(val);
        }
    }

    if let (Some(first), Some(last)) = (raw_output.find('{'), raw_output.rfind('}'))
        && first < last
    {
        let slice = &raw_output[first..=last];
        if let Ok(val) = serde_json::from_str::<Value>(slice)
            && val.is_object()
        {
            return Ok(val);
        }
    }

    let preview: String = raw_output.chars().take(240).collect();
    Err(format!(
        "Expected JSON object from guest daemon, got: {preview}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enroll_command_pipes_base64_and_hides_token() {
        let creds = credentials_json("m1", "t1", "secret-tok-123", "o1");
        let cmd = enroll_command("https://fleet.example", &creds);
        assert!(cmd.contains("base64 -d"));
        assert!(cmd.contains("enroll --server-url 'https://fleet.example'"));
        assert!(!cmd.contains("secret-tok-123"));
    }

    #[test]
    fn upstream_release_urls_match_version_or_latest() {
        assert_eq!(
            upstream_daemon_release_urls("0.25.0"),
            (
                "https://github.com/yet-another-ai/deskfleet/releases/download/v0.25.0/deskfleet-linux-arm64.tar.gz".into(),
                "https://github.com/yet-another-ai/deskfleet/releases/latest/download/deskfleet-linux-arm64.tar.gz".into(),
            )
        );
        let (p, f) = upstream_daemon_release_urls("0.0.0");
        assert_eq!(p, f);
        assert!(p.ends_with("/latest/download/deskfleet-linux-arm64.tar.gz"));
    }

    #[test]
    fn parse_exec_header_and_probe_output() {
        let req = format_exec_request(7, "echo hi\n");
        assert_eq!(req, b"7 8\necho hi\n");
        assert_eq!(
            parse_exec_response_header("7 0 12"),
            Some(ExecResponseHeader {
                id: 7,
                exit_code: 0,
                byte_length: 12,
            })
        );
        assert_eq!(parse_exec_response_header("bad"), None);

        let probe = parse_daemon_probe_output("STATE alive ready 128\nhello\n").unwrap();
        assert!(probe.alive);
        assert!(probe.discovery_ready);
        assert_eq!(probe.next_offset, 128);
        assert_eq!(probe.log_chunk, "hello\n");
        assert!(parse_daemon_probe_output("garbage").is_none());
    }

    #[test]
    fn extract_json_handles_noisy_output() {
        let raw = "warning: something\n{\"machineName\":\"Phone\",\"registrations\":[]}\n";
        let v = extract_json_object(raw).unwrap();
        assert_eq!(v["machineName"], "Phone");
    }

    #[test]
    fn format_bytes_and_memory_recommendations() {
        assert_eq!(format_byte_count(512), "512 B");
        assert_eq!(format_byte_count(1536), "1.5 KiB");
        assert_eq!(format_byte_count(342 * 1024 * 1024), "342.0 MiB");
        let gib = 1024 * 1024 * 1024;
        assert_eq!(recommended_memory_mib(4 * gib), 512);
        assert_eq!(recommended_memory_mib(8 * gib), 1024);
        assert_eq!(recommended_code_range_mib(8 * gib), 192);
    }

    #[test]
    fn configure_network_dedupes_dns_and_rejects_invalid() {
        let cmd = configure_guest_network_and_clock_command(
            1_700_000_000,
            &["8.8.8.8".into(), "bad-ip".into(), "192.168.1.1".into()],
        );
        assert!(cmd.contains(
            "nameserver 10.0.2.3\nnameserver 8.8.8.8\nnameserver 192.168.1.1\nnameserver 1.1.1.1"
        ));
        assert!(!cmd.contains("bad-ip"));
    }

    #[test]
    fn ensure_daemon_running_injects_extra_env_and_proxy() {
        let proxy = ProxyConfig {
            http_proxy: Some("http://192.168.1.2:7890".into()),
            https_proxy: Some("http://192.168.1.2:7890".into()),
        };
        let cmd = ensure_daemon_running_command(
            Some(&proxy),
            &[
                (
                    "DESKFLEET_ANDROID_SCRCPY_SERVER".into(),
                    "/opt/deskfleet/scrcpy-server.jar".into(),
                ),
                ("DESKFLEET_ANDROID_SCRCPY_VERSION".into(), "3.1".into()),
            ],
        );
        assert!(cmd.contains("export NODE_USE_ENV_PROXY=1"));
        assert!(
            cmd.contains(
                "export DESKFLEET_ANDROID_SCRCPY_SERVER='/opt/deskfleet/scrcpy-server.jar'"
            )
        );
        assert!(cmd.contains("export DESKFLEET_ANDROID_SCRCPY_VERSION='3.1'"));
    }

    #[test]
    fn apt_and_stage_file_commands() {
        assert!(ensure_apt_packages_command(&[], None).is_none());
        let apt = ensure_apt_packages_command(&["adb".into()], None).unwrap();
        assert!(apt.contains("dpkg-query"));
        assert!(apt.contains("install -y --no-install-recommends 'adb'"));

        let stage = stage_guest_file_command("/opt/deskfleet/scrcpy-server.jar", b"jar", 0o644);
        assert!(stage.contains("chmod 0644"));
        assert!(stage.contains("base64 -d"));
    }
}
