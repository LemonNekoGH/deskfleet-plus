// Copyright (c) DeskFleet contributors. Licensed under the Apache License, Version 2.0.
// Direct guest host-settings JSON reader/writer (`~/.deskfleet/*.json`), avoiding 146 MB Bun CLI cold-starts.
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde_json::{Map, Value, json};

use crate::commands::{DAEMON_BINARY_PATH, shell_quote};

const DEFAULT_HOST_SETTINGS_DIR: &str = "/root/.deskfleet";
const REMOTE_AGENT_SETTINGS_FILE: &str = "remote-agent-settings.json";
const WORKTREE_PREFERENCES_FILE: &str = "worktree-preferences.json";
const WORKTREE_SETTINGS_FILE: &str = "worktree-settings.json";

const REMOTE_AGENT_KEYS: [&str; 6] = [
    "allowRead",
    "allowOperate",
    "allowSessions",
    "allowWorkspaces",
    "allowSuperAgent",
    "allowLocalCrossWorkspace",
];

const CLEANUP_BOOL_KEYS: [&str; 5] = ["archived", "merged", "inactive", "settled", "unchanged"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsFile {
    RemoteAgents,
    WorktreePreferences,
    WorktreeSettings,
}

impl SettingsFile {
    const fn tag(self) -> &'static str {
        match self {
            Self::RemoteAgents => "remoteAgents",
            Self::WorktreePreferences => "worktreePreferences",
            Self::WorktreeSettings => "worktreeSettings",
        }
    }

    const fn filename(self) -> &'static str {
        match self {
            Self::RemoteAgents => REMOTE_AGENT_SETTINGS_FILE,
            Self::WorktreePreferences => WORKTREE_PREFERENCES_FILE,
            Self::WorktreeSettings => WORKTREE_SETTINGS_FILE,
        }
    }
}

fn unknown_key_err(key: &str) -> String {
    format!(
        "Unknown setting key: {key}. Run 'deskfleet-daemon settings --help' to list supported keys."
    )
}

pub fn default_remote_agent_settings() -> Value {
    json!({
        "allowRead": false,
        "allowOperate": false,
        "allowSessions": false,
        "allowWorkspaces": false,
        "allowSuperAgent": false,
        "allowLocalCrossWorkspace": false,
    })
}

pub fn default_worktree_preferences() -> Value {
    json!({
        "branchNaming": "semantic",
        "cleanup": {
            "archived": true,
            "merged": true,
            "inactive": true,
            "inactiveDays": 5,
            "settled": true,
            "settledDays": 6,
            "unchanged": true,
            "keepLocalChanges": "uncommitted",
        }
    })
}

pub fn parse_remote_agent_settings(
    value: &Value,
    allow_headless_partial: bool,
) -> Result<Value, String> {
    let Some(input) = value.as_object() else {
        return Err("Invalid remote agent settings".into());
    };
    for key in input.keys() {
        if !REMOTE_AGENT_KEYS.contains(&key.as_str()) {
            return Err(format!("Invalid remote agent setting key: {key}"));
        }
    }

    let headless_only = allow_headless_partial
        && !input.is_empty()
        && input
            .keys()
            .all(|k| k == "allowSuperAgent" || k == "allowLocalCrossWorkspace");

    let req_bool = |key: &str, default_when_missing: bool| -> Result<bool, String> {
        match input.get(key) {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| format!("Invalid remote agent setting: {key}")),
            None if default_when_missing => Ok(false),
            None => Err(format!("Missing required remote agent setting: {key}")),
        }
    };

    let mut out = Map::with_capacity(REMOTE_AGENT_KEYS.len());
    out.insert(
        "allowRead".into(),
        Value::Bool(req_bool("allowRead", headless_only)?),
    );
    out.insert(
        "allowOperate".into(),
        Value::Bool(req_bool("allowOperate", headless_only)?),
    );
    for key in &REMOTE_AGENT_KEYS[2..] {
        out.insert((*key).into(), Value::Bool(req_bool(key, true)?));
    }
    Ok(Value::Object(out))
}

pub fn validate_worktree_preferences(value: &Value) -> Result<Value, String> {
    let Some(input) = value.as_object() else {
        return Err("Invalid worktree preferences".into());
    };
    let branch_naming = input
        .get("branchNaming")
        .and_then(Value::as_str)
        .filter(|v| *v == "semantic" || *v == "session")
        .ok_or_else(|| "Invalid worktree branch naming".to_string())?;
    let Some(cleanup) = input.get("cleanup").and_then(Value::as_object) else {
        return Err("Invalid worktree cleanup preferences".into());
    };

    let mut cleanup_out = Map::with_capacity(8);
    for key in CLEANUP_BOOL_KEYS {
        let flag = cleanup
            .get(key)
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("Invalid worktree cleanup preference: {key}"))?;
        cleanup_out.insert(key.into(), Value::Bool(flag));
    }
    for (key, min) in [("inactiveDays", 1i64), ("settledDays", 0i64)] {
        let days = cleanup
            .get(key)
            .and_then(Value::as_i64)
            .filter(|&n| (min..=3650).contains(&n))
            .ok_or_else(|| format!("{key} must be a whole number between {min} and 3650"))?;
        cleanup_out.insert(key.into(), Value::from(days));
    }
    let keep = cleanup
        .get("keepLocalChanges")
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "uncommitted" | "all" | "none"))
        .ok_or_else(|| "Invalid local changes protection".to_string())?;
    cleanup_out.insert("keepLocalChanges".into(), Value::String(keep.into()));

    Ok(json!({
        "branchNaming": branch_naming,
        "cleanup": Value::Object(cleanup_out),
    }))
}

fn validate_worktree_root(root: Option<&str>) -> Result<(), String> {
    if let Some(p) = root
        && (!p.starts_with('/') || p.contains('\0'))
    {
        return Err("Worktree root must be an absolute directory path or null".into());
    }
    Ok(())
}

fn parse_worktree_root_file(value: &Value) -> Result<Option<String>, String> {
    let Some(obj) = value.as_object() else {
        return Err("Invalid worktree settings".into());
    };
    let Some(root_val) = obj.get("root") else {
        return Err("Invalid worktree settings".into());
    };
    match root_val {
        Value::Null => Ok(None),
        Value::String(s) => {
            validate_worktree_root(Some(s))?;
            Ok(Some(s.clone()))
        }
        _ => Err("Worktree root must be an absolute directory path or null".into()),
    }
}

const FILE_END_MARKER: &str = "===DESKFLEET_SETTINGS_EOF_7a9c2e===";

fn build_read_files_command(files: &[SettingsFile]) -> String {
    let q_daemon = shell_quote(DAEMON_BINARY_PATH);
    let q_default_dir = shell_quote(DEFAULT_HOST_SETTINGS_DIR);
    let mut lines = vec![
        "set -eu".to_string(),
        "# DESKFLEET_SETTINGS_OP=read".to_string(),
        format!("if [ ! -x {q_daemon} ]; then exit 127; fi"),
        format!(
            "dir=\"${{DESKFLEET_DAEMON_DIRECTORY:-{}}}\"",
            q_default_dir.trim_matches('\'')
        ),
        "emit_file() {".to_string(),
        "  tag=\"$1\"; path=\"$dir/$2\"".to_string(),
        "  if [ -e \"$path\" ]; then".to_string(),
        "    printf 'FILE %s PRESENT\\n' \"$tag\"".to_string(),
        "    cat \"$path\"".to_string(),
        format!("    printf '\\n{FILE_END_MARKER} %s\\n' \"$tag\""),
        "  else".to_string(),
        "    printf 'FILE %s MISSING\\n' \"$tag\"".to_string(),
        "  fi".to_string(),
        "}".to_string(),
    ];
    for file in files {
        lines.push(format!(
            "emit_file {} {}",
            shell_quote(file.tag()),
            shell_quote(file.filename())
        ));
    }
    lines.join("\n")
}

fn parse_read_files_output(
    raw_output: &str,
    expected: &[SettingsFile],
) -> Result<Vec<(SettingsFile, Option<Value>)>, String> {
    let mut decoded: Vec<(SettingsFile, Option<Value>)> = Vec::with_capacity(expected.len());
    let all_lines: Vec<&str> = raw_output.lines().collect();
    for &file in expected {
        let missing_line = format!("FILE {} MISSING", file.tag());
        let present_line = format!("FILE {} PRESENT", file.tag());
        let end_line = format!("{FILE_END_MARKER} {}", file.tag());
        let mut found: Option<Option<Value>> = None;
        let mut idx = 0;
        while idx < all_lines.len() {
            let trimmed = all_lines[idx].trim();
            if trimmed == missing_line {
                found = Some(None);
                break;
            }
            if trimmed == present_line {
                let start = idx + 1;
                let mut end = None;
                for (scan, candidate) in all_lines.iter().enumerate().skip(start) {
                    if candidate.trim() == end_line {
                        end = Some(scan);
                        break;
                    }
                }
                let Some(end_idx) = end else {
                    return Err(format!(
                        "Unterminated {} block in guest settings output",
                        file.tag()
                    ));
                };
                let body = all_lines[start..end_idx].join("\n");
                let parsed: Value = serde_json::from_str(&body)
                    .map_err(|e| format!("Malformed {}: {e}", file.filename()))?;
                found = Some(Some(parsed));
                break;
            }
            idx += 1;
        }
        let entry = found.ok_or_else(|| {
            let preview: String = raw_output.chars().take(200).collect();
            format!(
                "Missing {} marker in guest settings output: {preview}",
                file.tag()
            )
        })?;
        decoded.push((file, entry));
    }
    Ok(decoded)
}

fn build_write_files_command(
    writes: &[(SettingsFile, String)],
    ensure_worktree_root_dir: Option<&str>,
) -> String {
    let q_daemon = shell_quote(DAEMON_BINARY_PATH);
    let q_default_dir = shell_quote(DEFAULT_HOST_SETTINGS_DIR);
    let mut lines = vec![
        "set -eu".to_string(),
        "# DESKFLEET_SETTINGS_OP=write".to_string(),
        format!("if [ ! -x {q_daemon} ]; then exit 127; fi"),
        format!(
            "dir=\"${{DESKFLEET_DAEMON_DIRECTORY:-{}}}\"",
            q_default_dir.trim_matches('\'')
        ),
        "[ -d \"$dir\" ] || mkdir -p -m 0700 \"$dir\"".to_string(),
        "umask 077".to_string(),
    ];
    if let Some(root_dir) = ensure_worktree_root_dir {
        let q_root = shell_quote(root_dir);
        lines.push(format!("mkdir -p -m 0700 {q_root}"));
        lines.push(format!(
            "if [ ! -d {q_root} ] || [ ! -w {q_root} ] || [ ! -x {q_root} ]; then echo 'Worktree root must be a writable directory' >&2; exit 1; fi"
        ));
    }
    for (idx, (file, pretty_json)) in writes.iter().enumerate() {
        let q_file = shell_quote(file.filename());
        lines.push(format!("target_{idx}=\"$dir/\"{q_file}"));
        lines.push(format!("tmp_{idx}=\"$target_{idx}.$$.tmp\""));
        if pretty_json.bytes().all(|b| b.is_ascii() && b != b'\'') {
            let q_body = shell_quote(pretty_json);
            lines.push(format!("printf '%s\\n' {q_body} >\"$tmp_{idx}\""));
        } else {
            let payload = format!("{pretty_json}\n");
            let encoded = shell_quote(&BASE64_STANDARD.encode(payload.as_bytes()));
            lines.push(format!("printf '%s' {encoded} | base64 -d >\"$tmp_{idx}\""));
        }
        lines.push(format!("mv -f \"$tmp_{idx}\" \"$target_{idx}\""));
    }
    lines.join("\n")
}

fn read_files<F>(
    files: &[SettingsFile],
    run_guest: &mut F,
) -> Result<Vec<(SettingsFile, Option<Value>)>, String>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let out = run_guest(&build_read_files_command(files))?;
    parse_read_files_output(&out, files)
}

fn lookup_file(entries: &[(SettingsFile, Option<Value>)], target: SettingsFile) -> Option<&Value> {
    entries
        .iter()
        .find_map(|(f, v)| (*f == target).then_some(v.as_ref()).flatten())
}

fn decode_remote_agents(entries: &[(SettingsFile, Option<Value>)]) -> Result<Value, String> {
    match lookup_file(entries, SettingsFile::RemoteAgents) {
        Some(val) => parse_remote_agent_settings(val, true),
        None => Ok(default_remote_agent_settings()),
    }
}

fn decode_worktree_preferences(entries: &[(SettingsFile, Option<Value>)]) -> Result<Value, String> {
    match lookup_file(entries, SettingsFile::WorktreePreferences) {
        Some(val) => validate_worktree_preferences(val),
        None => Ok(default_worktree_preferences()),
    }
}

fn decode_worktree_root(
    entries: &[(SettingsFile, Option<Value>)],
) -> Result<Option<String>, String> {
    match lookup_file(entries, SettingsFile::WorktreeSettings) {
        Some(val) => parse_worktree_root_file(val),
        None => Ok(None),
    }
}

fn merge_worktrees_tree(root: Option<String>, prefs: &Value) -> Value {
    let mut map = Map::with_capacity(3);
    map.insert("root".into(), root.map_or(Value::Null, Value::String));
    if let Some(obj) = prefs.as_object() {
        for (k, v) in obj {
            map.insert(k.clone(), v.clone());
        }
    }
    Value::Object(map)
}

fn parse_cli_scalar(key: &str, raw: &str, sample: &Value) -> Result<Value, String> {
    match sample {
        Value::Bool(_) => match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!("Invalid value for {key}: expected true or false")),
        },
        Value::Number(_) => {
            if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                let parsed = raw
                    .parse::<i64>()
                    .map_err(|_| format!("Invalid value for {key}: expected a whole number"))?;
                Ok(Value::from(parsed))
            } else {
                Err(format!("Invalid value for {key}: expected a whole number"))
            }
        }
        _ => Ok(Value::String(raw.to_string())),
    }
}

fn read_json_path<'a>(root: &'a Value, path: &[&str], full_key: &str) -> Result<&'a Value, String> {
    let mut cur = root;
    for &seg in path {
        let Some(obj) = cur.as_object() else {
            return Err(unknown_key_err(full_key));
        };
        let Some(next) = obj.get(seg) else {
            return Err(unknown_key_err(full_key));
        };
        cur = next;
    }
    Ok(cur)
}

fn replace_json_path(target: &Value, path: &[&str], replacement: Value) -> Value {
    let Some((&head, tail)) = path.split_first() else {
        return replacement;
    };
    let mut out = target.as_object().cloned().unwrap_or_default();
    let next_val = if tail.is_empty() {
        replacement
    } else {
        let child = out
            .get(head)
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        replace_json_path(&child, tail, replacement)
    };
    out.insert(head.to_string(), next_val);
    Value::Object(out)
}

fn default_tree() -> Value {
    json!({
        "remoteAgents": default_remote_agent_settings(),
        "worktrees": merge_worktrees_tree(None, &default_worktree_preferences()),
    })
}

fn pretty_json(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value)
        .map_err(|e| format!("Failed to serialize settings JSON: {e}"))
}

/// Executes `deskfleet-daemon settings`-compatible operations (`get`, `put`, `set`, `reset`)
/// directly against `/root/.deskfleet/*.json` over a fast `/bin/sh` call without cold-starting Bun.
pub fn execute_settings_args<F>(args: &[String], mut run_guest: F) -> Result<String, String>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let action = args.first().map(String::as_str).unwrap_or("get");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };

    match action {
        "get" => {
            if rest.len() > 1 {
                return Err("Usage: deskfleet-daemon settings get [key]".into());
            }
            let Some(key) = rest.first().map(String::as_str) else {
                let entries = read_files(
                    &[
                        SettingsFile::RemoteAgents,
                        SettingsFile::WorktreePreferences,
                        SettingsFile::WorktreeSettings,
                    ],
                    &mut run_guest,
                )?;
                let remote = decode_remote_agents(&entries)?;
                let root = decode_worktree_root(&entries)?;
                let prefs = decode_worktree_preferences(&entries)?;
                return pretty_json(&json!({
                    "remoteAgents": remote,
                    "worktrees": merge_worktrees_tree(root, &prefs),
                }));
            };

            let path: Vec<&str> = key.split('.').collect();
            let defaults = default_tree();
            let _ = read_json_path(&defaults, &path, key)?;

            if path[0] == "remoteAgents" {
                let entries = read_files(&[SettingsFile::RemoteAgents], &mut run_guest)?;
                let remote = decode_remote_agents(&entries)?;
                return pretty_json(read_json_path(&remote, &path[1..], key)?);
            }
            if key == "worktrees.root" {
                let entries = read_files(&[SettingsFile::WorktreeSettings], &mut run_guest)?;
                let root = decode_worktree_root(&entries)?;
                return pretty_json(&root.map_or(Value::Null, Value::String));
            }
            if key == "worktrees" {
                let entries = read_files(
                    &[
                        SettingsFile::WorktreeSettings,
                        SettingsFile::WorktreePreferences,
                    ],
                    &mut run_guest,
                )?;
                let root = decode_worktree_root(&entries)?;
                let prefs = decode_worktree_preferences(&entries)?;
                return pretty_json(&merge_worktrees_tree(root, &prefs));
            }
            let entries = read_files(&[SettingsFile::WorktreePreferences], &mut run_guest)?;
            let prefs = decode_worktree_preferences(&entries)?;
            pretty_json(read_json_path(&prefs, &path[1..], key)?)
        }
        "put" => {
            if rest.len() != 2 {
                return Err("Usage: settings put <remoteAgents|worktrees> <json>".into());
            }
            let section = rest[0].as_str();
            let parsed_input: Value = serde_json::from_str(&rest[1])
                .map_err(|e| format!("Invalid JSON payload for {section}: {e}"))?;
            match section {
                "remoteAgents" => {
                    let normalized = parse_remote_agent_settings(&parsed_input, false)?;
                    let serialized = pretty_json(&normalized)?;
                    let cmd = build_write_files_command(
                        &[(SettingsFile::RemoteAgents, serialized.clone())],
                        None,
                    );
                    run_guest(&cmd)?;
                    Ok(serialized)
                }
                "worktrees" => {
                    let normalized = validate_worktree_preferences(&parsed_input)?;
                    let serialized = pretty_json(&normalized)?;
                    let cmd = build_write_files_command(
                        &[(SettingsFile::WorktreePreferences, serialized.clone())],
                        None,
                    );
                    run_guest(&cmd)?;
                    Ok(serialized)
                }
                _ => Err(unknown_key_err(section)),
            }
        }
        "set" | "reset" => {
            let (key, raw) = if action == "set" {
                if rest.len() != 2 {
                    return Err("Usage: deskfleet-daemon settings set <key> <value>".into());
                }
                (rest[0].as_str(), Some(rest[1].as_str()))
            } else {
                if rest.len() != 1 {
                    return Err("Usage: deskfleet-daemon settings reset <key>".into());
                }
                (rest[0].as_str(), None)
            };

            let path: Vec<&str> = key.split('.').collect();
            let defaults = default_tree();
            let fallback = read_json_path(&defaults, &path, key)?.clone();
            if raw.is_some() && fallback.is_object() {
                return Err(unknown_key_err(key));
            }
            let next = match raw {
                Some(r) => parse_cli_scalar(key, r, &fallback)?,
                None => fallback,
            };

            if path[0] == "remoteAgents" {
                let updated = if path.len() == 1 {
                    parse_remote_agent_settings(&next, false)?
                } else {
                    let entries = read_files(&[SettingsFile::RemoteAgents], &mut run_guest)?;
                    let current = decode_remote_agents(&entries)?;
                    parse_remote_agent_settings(
                        &replace_json_path(&current, &path[1..], next),
                        false,
                    )?
                };
                let serialized = pretty_json(&updated)?;
                let cmd = build_write_files_command(
                    &[(SettingsFile::RemoteAgents, serialized.clone())],
                    None,
                );
                run_guest(&cmd)?;
                return Ok(serialized);
            }

            if key == "worktrees" {
                let root_json = pretty_json(&json!({ "root": null }))?;
                let prefs = default_worktree_preferences();
                let prefs_json = pretty_json(&prefs)?;
                let cmd = build_write_files_command(
                    &[
                        (SettingsFile::WorktreeSettings, root_json),
                        (SettingsFile::WorktreePreferences, prefs_json),
                    ],
                    None,
                );
                run_guest(&cmd)?;
                return pretty_json(&merge_worktrees_tree(None, &prefs));
            }

            if key == "worktrees.root" {
                if raw == Some("null") {
                    return Err(
                        "Use 'deskfleet-daemon settings reset worktrees.root' to restore the default worktree root"
                            .into(),
                    );
                }
                validate_worktree_root(raw)?;
                let root_obj = json!({ "root": raw });
                let serialized = pretty_json(&root_obj)?;
                let cmd = build_write_files_command(
                    &[(SettingsFile::WorktreeSettings, serialized.clone())],
                    raw,
                );
                run_guest(&cmd)?;
                return Ok(serialized);
            }

            let updated = if path.as_slice() == ["worktrees", "cleanup"] {
                let entries = read_files(&[SettingsFile::WorktreePreferences], &mut run_guest)?;
                let current = decode_worktree_preferences(&entries)?;
                validate_worktree_preferences(&replace_json_path(&current, &["cleanup"], next))?
            } else {
                let entries = read_files(&[SettingsFile::WorktreePreferences], &mut run_guest)?;
                let current = decode_worktree_preferences(&entries)?;
                validate_worktree_preferences(&replace_json_path(&current, &path[1..], next))?
            };
            let serialized = pretty_json(&updated)?;
            let cmd = build_write_files_command(
                &[(SettingsFile::WorktreePreferences, serialized.clone())],
                None,
            );
            run_guest(&cmd)?;
            Ok(serialized)
        }
        _ => Err(format!(
            "Unknown settings action: {action}. Use get, put, set, or reset."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeGuestFs {
        files: HashMap<String, String>,
        calls: usize,
    }

    impl FakeGuestFs {
        fn new() -> Self {
            Self {
                files: HashMap::new(),
                calls: 0,
            }
        }

        fn run(&mut self, script: &str) -> Result<String, String> {
            self.calls += 1;
            assert!(!script.contains("deskfleet-daemon' settings"));
            if script.contains("# DESKFLEET_SETTINGS_OP=read") {
                let mut out = String::new();
                for file in [
                    SettingsFile::RemoteAgents,
                    SettingsFile::WorktreePreferences,
                    SettingsFile::WorktreeSettings,
                ] {
                    let needle = format!("emit_file '{}' '{}'", file.tag(), file.filename());
                    if script.contains(&needle) {
                        if let Some(body) = self.files.get(file.filename()) {
                            out.push_str(&format!(
                                "FILE {} PRESENT\n{body}\n{FILE_END_MARKER} {}\n",
                                file.tag(),
                                file.tag()
                            ));
                        } else {
                            out.push_str(&format!("FILE {} MISSING\n", file.tag()));
                        }
                    }
                }
                return Ok(out);
            }
            if script.contains("# DESKFLEET_SETTINGS_OP=write") {
                assert!(!script.contains("\nsync "));
                for line in script.lines() {
                    if let Some(idx_rest) = line.strip_prefix("target_")
                        && let Some((idx, quoted_file)) = idx_rest.split_once("=\"$dir/\"")
                    {
                        let filename = quoted_file.trim_matches('\'');
                        let direct_prefix =
                            format!("tmp_{idx}=\"$target_{idx}.$$.tmp\"\nprintf '%s\\n' '");
                        let direct_suffix = format!("' >\"$tmp_{idx}\"");
                        if let Some((_, after_prefix)) = script.split_once(&direct_prefix)
                            && let Some((raw_json, _)) = after_prefix.split_once(&direct_suffix)
                        {
                            self.files
                                .insert(filename.to_string(), format!("{raw_json}\n"));
                            continue;
                        }
                        for wline in script.lines() {
                            if wline.contains(&format!(">\"$tmp_{idx}\""))
                                && let Some(after) = wline.strip_prefix("printf '%s' '")
                                && let Some((b64, _)) = after.split_once("' | base64 -d")
                            {
                                let decoded =
                                    String::from_utf8(BASE64_STANDARD.decode(b64).unwrap())
                                        .unwrap();
                                self.files.insert(filename.to_string(), decoded);
                            }
                        }
                    }
                }
                return Ok(String::new());
            }
            Err(format!("unexpected script: {script}"))
        }
    }

    #[test]
    fn put_and_get_sections_each_take_one_guest_call_without_daemon_cli() {
        let mut fs = FakeGuestFs::new();

        // Initial full probe reads defaults in 1 shell call.
        let initial: Value =
            serde_json::from_str(&execute_settings_args(&["get".into()], |s| fs.run(s)).unwrap())
                .unwrap();
        assert_eq!(fs.calls, 1);
        assert_eq!(initial["remoteAgents"]["allowRead"], false);
        assert_eq!(initial["worktrees"]["branchNaming"], "semantic");
        assert_eq!(initial["worktrees"]["root"], Value::Null);

        // `put remoteAgents` validates and writes in 1 shell call (no preliminary read).
        fs.calls = 0;
        let saved_remote: Value = serde_json::from_str(
            &execute_settings_args(
                &[
                    "put".into(),
                    "remoteAgents".into(),
                    r#"{"allowRead":true,"allowOperate":true,"allowSuperAgent":true}"#.into(),
                ],
                |s| fs.run(s),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fs.calls, 1);
        assert_eq!(saved_remote["allowRead"], true);
        assert_eq!(saved_remote["allowOperate"], true);
        assert_eq!(saved_remote["allowSuperAgent"], true);
        assert_eq!(saved_remote["allowSessions"], false);

        // `get remoteAgents` reads back in 1 shell call.
        fs.calls = 0;
        let read_back: Value = serde_json::from_str(
            &execute_settings_args(&["get".into(), "remoteAgents".into()], |s| fs.run(s)).unwrap(),
        )
        .unwrap();
        assert_eq!(fs.calls, 1);
        assert_eq!(read_back, saved_remote);

        // `put worktrees` validates and writes in 1 shell call.
        fs.calls = 0;
        let next_wt = json!({
            "branchNaming": "session",
            "cleanup": {
                "archived": false,
                "merged": true,
                "inactive": true,
                "inactiveDays": 14,
                "settled": true,
                "settledDays": 0,
                "unchanged": false,
                "keepLocalChanges": "all"
            }
        });
        let saved_wt: Value = serde_json::from_str(
            &execute_settings_args(
                &["put".into(), "worktrees".into(), next_wt.to_string()],
                |s| fs.run(s),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fs.calls, 1);
        assert_eq!(saved_wt, next_wt);
    }

    #[test]
    fn cli_set_reset_and_malformed_file_semantics_match_upstream() {
        let mut fs = FakeGuestFs::new();
        // Headless partial file with only allowSuperAgent defaults allowRead/allowOperate to false.
        fs.files.insert(
            REMOTE_AGENT_SETTINGS_FILE.into(),
            r#"{"allowSuperAgent":true}"#.into(),
        );
        let remote: Value = serde_json::from_str(
            &execute_settings_args(&["get".into(), "remoteAgents".into()], |s| fs.run(s)).unwrap(),
        )
        .unwrap();
        assert_eq!(remote["allowRead"], false);
        assert_eq!(remote["allowSuperAgent"], true);

        // Leaf `set` and `reset` continue to work.
        execute_settings_args(
            &[
                "set".into(),
                "worktrees.cleanup.inactiveDays".into(),
                "10".into(),
            ],
            |s| fs.run(s),
        )
        .unwrap();
        let wt: Value = serde_json::from_str(
            &execute_settings_args(&["get".into(), "worktrees".into()], |s| fs.run(s)).unwrap(),
        )
        .unwrap();
        assert_eq!(wt["cleanup"]["inactiveDays"], 10);

        execute_settings_args(&["reset".into(), "worktrees".into()], |s| fs.run(s)).unwrap();
        let reset_wt: Value = serde_json::from_str(
            &execute_settings_args(&["get".into(), "worktrees".into()], |s| fs.run(s)).unwrap(),
        )
        .unwrap();
        assert_eq!(reset_wt["cleanup"]["inactiveDays"], 5);

        // Malformed JSON file is reported instead of silently resetting.
        fs.files
            .insert(WORKTREE_PREFERENCES_FILE.into(), "{".into());
        assert!(execute_settings_args(&["get".into(), "worktrees".into()], |s| fs.run(s)).is_err());
    }
}
