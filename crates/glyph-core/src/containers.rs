use crate::ssh::{posix_quote, sh_wrap, ExecOptions, SshSession};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerSummary {
    pub id: String,
    pub image: String,
    pub name: String,
    pub status: String,
    pub state: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerDetails {
    pub raw_json: String,
    pub network_mode: String,
    pub ports: String,
    pub command: String,
    pub restart_policy: String,
    pub mem_usage: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
}

impl ContainerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

pub fn parse_container_list(output: &str) -> Result<Vec<ContainerSummary>> {
    let trimmed = output.trim();
    if trimmed.contains("command not found")
        || trimmed.contains("Cannot connect to the Docker daemon")
        || trimmed.contains("permission denied while trying to connect")
    {
        return Err(anyhow!("{}", trimmed));
    }

    let mut list = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            let id = v["id"].as_str().unwrap_or("").to_string();
            let image = v["image"].as_str().unwrap_or("").to_string();
            let name = v["name"].as_str().unwrap_or("").to_string();
            let status = v["status"].as_str().unwrap_or("").to_string();
            let state = v["state"].as_str().unwrap_or("").to_string();
            if !id.is_empty() || !name.is_empty() {
                list.push(ContainerSummary {
                    id,
                    image,
                    name,
                    status,
                    state,
                });
            }
        }
    }
    Ok(list)
}

pub fn parse_container_inspect(raw_json: &str, mem_usage: String) -> ContainerDetails {
    let parsed: Option<Value> = serde_json::from_str::<Value>(raw_json)
        .ok()
        .and_then(|v| v.as_array().and_then(|a| a.first().cloned()).or(Some(v)));

    let Some(root) = parsed else {
        return ContainerDetails {
            raw_json: raw_json.to_string(),
            network_mode: "—".to_string(),
            ports: "—".to_string(),
            command: "—".to_string(),
            restart_policy: "—".to_string(),
            mem_usage,
        };
    };

    let pretty = serde_json::to_string_pretty(&root).unwrap_or_else(|_| raw_json.to_string());

    let network_mode = root["NetworkSettings"]["Networks"]
        .as_object()
        .map(|obj| obj.keys().cloned().collect::<Vec<_>>().join(", "))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            root["HostConfig"]["NetworkMode"]
                .as_str()
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "None".to_string());

    let mut port_mappings = Vec::new();
    if let Some(ports_obj) = root["NetworkSettings"]["Ports"].as_object() {
        for (cport, bindings) in ports_obj {
            if let Some(arr) = bindings.as_array() {
                for b in arr {
                    let hip = b["HostIp"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("0.0.0.0");
                    let hport = b["HostPort"].as_str().unwrap_or("?");
                    port_mappings.push(format!("{hip}:{hport}->{cport}"));
                }
            } else {
                port_mappings.push(cport.clone());
            }
        }
    }
    let ports = if port_mappings.is_empty() {
        "None".to_string()
    } else {
        port_mappings.join(", ")
    };

    let entry = root["Config"]["Entrypoint"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let cmd = root["Config"]["Cmd"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let command = format!("{entry} {cmd}").trim().to_string();
    let restart_policy = root["HostConfig"]["RestartPolicy"]["Name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("no")
        .to_string();

    ContainerDetails {
        raw_json: pretty,
        network_mode,
        ports,
        command: if command.is_empty() {
            "—".to_string()
        } else {
            command
        },
        restart_policy,
        mem_usage,
    }
}

/// Accepts container IDs and names as Docker and Podman define them: an ASCII letter or
/// digit followed by letters, digits, `_`, `.` or `-`. The first-character rule matters:
/// a value such as `--all` would otherwise be read by the CLI as an option.
fn sanitize_container_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    let starts_ok = trimmed
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if !starts_ok
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(anyhow!("Invalid container identifier"));
    }
    Ok(trimmed.to_string())
}

/// Runtime name from the probe's stdout. Only the last non-empty line counts, so text a
/// shell start-up file prints before it does not read as "not installed".
fn parse_runtime_probe(stdout: &str) -> Option<&'static str> {
    match stdout.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some("docker") => Some("docker"),
        Some("podman") => Some("podman"),
        _ => None,
    }
}

const RUNTIME_PROBE: &str = "if command -v docker >/dev/null 2>&1; then echo docker; elif command -v podman >/dev/null 2>&1; then echo podman; else echo none; fi";

/// Stopping or restarting waits for the container's stop timeout (10 s by default, often
/// configured higher).
const CONTAINER_ACTION_TIMEOUT: Duration = Duration::from_secs(120);
/// `compose up` may pull images.
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(1800);

/// Shell command that brings a Compose project up or down with the given
/// runtime (`docker` or `podman`; both accept the `compose` subcommand).
fn compose_command(bin: &str, dir: &str, up: bool) -> String {
    let sub = if up { "up -d" } else { "down" };
    format!("cd {} && {bin} compose {sub}", posix_quote(dir))
}

fn sanitize_limit(val: &str) -> Result<String> {
    let trimmed = val.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.')
    {
        return Err(anyhow!("Invalid resource limit \"{val}\""));
    }
    Ok(trimmed.to_string())
}

impl SshSession {
    async fn detect_container_runtime(&self) -> Result<&'static str> {
        let out = self
            .exec_with(&sh_wrap(RUNTIME_PROBE), ExecOptions::internal())
            .await?;
        parse_runtime_probe(&out.stdout)
            .ok_or_else(|| anyhow!("Docker or Podman is not installed on this server."))
    }

    pub async fn list_containers(&self) -> Result<(String, Vec<ContainerSummary>)> {
        let bin = self.detect_container_runtime().await?;
        let cmd = format!(
            "{bin} ps -a --format '{{\"id\":\"{{{{.ID}}}}\", \"image\":\"{{{{.Image}}}}\", \"name\":\"{{{{.Names}}}}\", \"status\":\"{{{{.Status}}}}\", \"state\":\"{{{{.State}}}}\"}}'"
        );
        let out = self.exec_with(&cmd, ExecOptions::internal()).await?;
        if !out.success() {
            return Err(anyhow!("{}", out.failure_message()));
        }
        let list = parse_container_list(&out.stdout)?;
        Ok((out.stdout, list))
    }

    /// Start, stop or restart a container. Success is decided by the exit status of the
    /// runtime, not by the text it prints (a container may be named `error-pages`).
    pub async fn container_action(&self, id: &str, action: ContainerAction) -> Result<()> {
        let cid = sanitize_container_id(id)?;
        let bin = self.detect_container_runtime().await?;
        let verb = action.as_str();
        let out = self
            .exec_with(
                &format!("{bin} {verb} {cid}"),
                ExecOptions::default().with_timeout(Some(CONTAINER_ACTION_TIMEOUT)),
            )
            .await?;
        if !out.success() {
            return Err(anyhow!("{}", out.failure_message()));
        }
        Ok(())
    }

    pub async fn container_inspect(&self, id: &str, is_running: bool) -> Result<ContainerDetails> {
        let cid = sanitize_container_id(id)?;
        let bin = self.detect_container_runtime().await?;
        let inspect_cmd = format!("{bin} inspect {cid}");
        let inspect_fut = self.exec_with(&inspect_cmd, ExecOptions::internal());
        let mem_fut = async {
            if is_running {
                let stats_cmd =
                    format!("{bin} stats --no-stream --format '{{{{.MemUsage}}}}' {cid}");
                match self.exec_with(&stats_cmd, ExecOptions::internal()).await {
                    Ok(out) if out.success() && !out.stdout.trim().is_empty() => {
                        out.stdout.trim().to_string()
                    }
                    _ => "—".to_string(),
                }
            } else {
                "Offline".to_string()
            }
        };
        let (raw, mem) = tokio::join!(inspect_fut, mem_fut);
        let raw = raw?;
        if !raw.success() {
            return Err(anyhow!("{}", raw.failure_message()));
        }
        Ok(parse_container_inspect(&raw.stdout, mem))
    }

    pub async fn container_logs(&self, id: &str, tail: u32) -> Result<String> {
        let cid = sanitize_container_id(id)?;
        let bin = self.detect_container_runtime().await?;
        let n = tail.clamp(10, 2000);
        // A container's own stderr is part of its log, so the streams stay interleaved.
        let out = self
            .exec_with(
                &format!("{bin} logs --tail {n} {cid}"),
                ExecOptions::default()
                    .with_timeout(Some(CONTAINER_ACTION_TIMEOUT))
                    .merged(),
            )
            .await?;
        if out.truncated {
            return Ok(format!(
                "{}\n[glyph: log output truncated]\n",
                out.stdout.trim_end()
            ));
        }
        if !out.success() {
            return Err(anyhow!("{}", out.failure_message()));
        }
        Ok(out.stdout)
    }

    pub async fn container_update(
        &self,
        id: &str,
        restart: Option<&str>,
        memory: Option<&str>,
        cpus: Option<&str>,
    ) -> Result<String> {
        let cid = sanitize_container_id(id)?;
        let bin = self.detect_container_runtime().await?;
        let mut args = Vec::new();
        if let Some(r) = restart.map(str::trim).filter(|s| !s.is_empty()) {
            match r {
                "no" | "on-failure" | "always" | "unless-stopped" => {
                    args.push(format!("--restart={r}"));
                }
                _ => return Err(anyhow!("Invalid restart policy \"{r}\"")),
            }
        }
        if let Some(m) = memory.map(str::trim).filter(|s| !s.is_empty()) {
            args.push(format!("--memory={}", sanitize_limit(m)?));
        }
        if let Some(c) = cpus.map(str::trim).filter(|s| !s.is_empty()) {
            args.push(format!("--cpus={}", sanitize_limit(c)?));
        }
        if args.is_empty() {
            return Ok("No settings changed.".to_string());
        }
        let out = self
            .exec_with(
                &format!("{bin} update {} {cid}", args.join(" ")),
                ExecOptions::default()
                    .with_timeout(Some(CONTAINER_ACTION_TIMEOUT))
                    .merged(),
            )
            .await?;
        if !out.success() {
            return Err(anyhow!("{}", out.failure_message()));
        }
        Ok(out.stdout)
    }

    pub async fn compose_action(&self, dir: &str, up: bool) -> Result<String> {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Compose directory path is required"));
        }
        // The runtime the server actually has: `docker compose` on a Podman-only
        // host fails with "docker: command not found".
        let bin = self.detect_container_runtime().await?;
        let cmd = compose_command(bin, trimmed, up);
        // Compose reports progress on stderr; keep it interleaved for display.
        let out = self
            .exec_with(
                &cmd,
                ExecOptions::default()
                    .with_timeout(Some(COMPOSE_TIMEOUT))
                    .merged(),
            )
            .await?;
        if !out.success() {
            return Err(anyhow!("{}", out.failure_message()));
        }
        Ok(out.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_ps_and_inspect() {
        let sample = r#"{"id":"abc123def","image":"nginx:alpine","name":"web-proxy","status":"Up 3 hours","state":"running"}
{"id":"zzz999","image":"postgres:16","name":"db","status":"Exited (0)","state":"exited"}"#;
        let list = parse_container_list(sample).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "web-proxy");
        assert_eq!(list[1].state, "exited");

        let inspect_json = r#"[{
            "Config": { "Entrypoint": ["/docker-entrypoint.sh"], "Cmd": ["nginx", "-g", "daemon off;"] },
            "HostConfig": { "RestartPolicy": { "Name": "unless-stopped" } },
            "NetworkSettings": {
                "Networks": { "bridge": {} },
                "Ports": { "80/tcp": [{ "HostIp": "0.0.0.0", "HostPort": "8080" }] }
            }
        }]"#;
        let details = parse_container_inspect(inspect_json, "12.5MiB / 2GiB".into());
        assert_eq!(details.network_mode, "bridge");
        assert_eq!(details.ports, "0.0.0.0:8080->80/tcp");
        assert_eq!(details.restart_policy, "unless-stopped");
        assert!(details.command.contains("nginx"));
    }

    #[test]
    fn container_ids_cannot_be_options() {
        for ok in ["abc123def", "web-proxy", "db_1", "app.v2", "0a1b2c"] {
            assert_eq!(sanitize_container_id(ok).unwrap(), ok);
        }
        assert_eq!(sanitize_container_id("  web  ").unwrap(), "web");
        for bad in [
            "", " ", "-a", "--all", "-", ".hidden", "_x", "a b", "a;b", "a$(id)", "a/b", "--",
            "名前",
        ] {
            assert!(sanitize_container_id(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn compose_uses_the_detected_runtime() {
        assert_eq!(
            compose_command("docker", "/srv/app", true),
            "cd '/srv/app' && docker compose up -d"
        );
        assert_eq!(
            compose_command("podman", "/srv/app", false),
            "cd '/srv/app' && podman compose down"
        );
        // The directory stays one quoted argument.
        let cmd = compose_command("podman", "/srv/my app; rm -rf /", false);
        assert!(cmd.starts_with("cd '/srv/my app; rm -rf /' && podman compose down"));
    }

    #[test]
    fn runtime_probe_ignores_shell_startup_noise() {
        assert_eq!(parse_runtime_probe("docker\n"), Some("docker"));
        assert_eq!(parse_runtime_probe("podman"), Some("podman"));
        assert_eq!(
            parse_runtime_probe("Welcome to prod-01!\nLast login: yesterday\n\ndocker\n\n"),
            Some("docker")
        );
        assert_eq!(parse_runtime_probe("none\n"), None);
        assert_eq!(parse_runtime_probe(""), None);
        // A banner that merely mentions docker is not a detection.
        assert_eq!(parse_runtime_probe("docker is great\nnone\n"), None);
    }
}
