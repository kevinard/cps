use super::Action;
use std::{
    collections::BTreeSet,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{image::State, plan::Plan};

pub(crate) struct LiveServices {
    reload: bool,
    restart: BTreeSet<String>,
    stop: BTreeSet<String>,
    /// Services that triggers reload or restart after they run, if active.
    trigger_reload: BTreeSet<String>,
    trigger_restart: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveJobs {
    reload: bool,
    restart: Vec<String>,
    /// Active services whose unit files the transaction removes, to stop
    /// before writing files.
    stop: Vec<String>,
    /// Services from `stop` that have been stopped. The journal records
    /// them before and after stopping, so an abort can start them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stopped: Vec<String>,
    /// Services to start after writing files: those that the aborted
    /// transaction stopped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    start: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    trigger_reload: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    trigger_restart: Vec<String>,
}

impl LiveServices {
    pub(crate) fn preview(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.stop.is_empty() {
            lines.push(format!(
                "Stop active services matching {}",
                self.stop.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if self.reload {
            lines.push("Reload the systemd manager".into());
        }
        if !self.restart.is_empty() {
            lines.push(format!(
                "Restart active services matching {}",
                self.restart.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if !self.trigger_reload.is_empty() {
            lines.push(format!(
                "Reload or restart active services {} after triggers",
                self.trigger_reload
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.trigger_restart.is_empty() {
            lines.push(format!(
                "Restart active services {} after triggers",
                self.trigger_restart
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines
    }

    pub(crate) fn plan(plan: &Plan, current: &State, next: &State) -> Self {
        let changed = plan
            .package_changes()
            .iter()
            .map(|change| change.name.as_str())
            .collect::<BTreeSet<_>>();
        // The plan was verified against these manifests, so its triggers exist.
        let (trigger_reload, trigger_restart) =
            crate::triggers::actuators(&plan.triggers, &next.installed).unwrap_or_default();
        let mut services = Self {
            reload: plan
                .systemd
                .iter()
                .any(|action| matches!(action, Action::Preset(_))),
            restart: BTreeSet::new(),
            stop: BTreeSet::new(),
            trigger_reload,
            trigger_restart,
        };
        for write in &plan.writes {
            if write.before == write.after && !write.detach {
                continue;
            }
            if let Some(path) = unit_path(&write.path) {
                services.reload = true;
                let name = path.split('/').next().unwrap_or(path);
                let name = name.strip_suffix(".d").unwrap_or(name);
                if service_name(name) {
                    services.restart.insert(name.to_owned());
                }
            }
        }
        for (path, managed) in &current.paths {
            let Some(unit) = unit_path(path).filter(|name| service_name(name)) else {
                continue;
            };
            if !next.paths.contains_key(path) {
                services.stop.insert(unit.to_owned());
                services.restart.remove(unit);
            } else if managed
                .owners
                .iter()
                .any(|owner| changed.contains(owner.as_str()))
            {
                services.restart.insert(unit.to_owned());
            }
        }
        services
    }

    pub(crate) fn active_jobs(&self) -> Result<LiveJobs> {
        let mut jobs = LiveJobs {
            reload: self.reload,
            stop: Vec::new(),
            stopped: Vec::new(),
            start: Vec::new(),
            restart: Vec::new(),
            trigger_reload: self.trigger_reload.iter().cloned().collect(),
            trigger_restart: self.trigger_restart.iter().cloned().collect(),
        };
        if !self.restart.is_empty() || !self.stop.is_empty() {
            let output = live_systemctl()
                .args([
                    "list-units",
                    "--type=service",
                    "--state=active,activating,reloading",
                    "--plain",
                    "--no-legend",
                    "--full",
                ])
                .output()
                .context("listing running services")?;
            ensure!(
                output.status.success(),
                "listing running services failed with {}",
                output.status
            );
            let units = std::str::from_utf8(&output.stdout)?;
            for unit in units
                .lines()
                .filter_map(|line| line.split_ascii_whitespace().next())
                .filter(|name| service_name(name))
            {
                if matches_service(&self.stop, unit) {
                    jobs.stop.push(unit.to_owned());
                } else if matches_service(&self.restart, unit) {
                    jobs.restart.push(unit.to_owned());
                }
            }
        }
        Ok(jobs)
    }

    pub(crate) fn check_jobs(&self, jobs: &LiveJobs) -> Result<()> {
        ensure!(
            self.reload == jobs.reload
                && jobs.trigger_reload.iter().eq(&self.trigger_reload)
                && jobs.trigger_restart.iter().eq(&self.trigger_restart)
                && jobs
                    .stop
                    .iter()
                    .chain(&jobs.stopped)
                    .all(|unit| service_name(unit) && matches_service(&self.stop, unit))
                && jobs
                    .restart
                    .iter()
                    .chain(&jobs.start)
                    .all(|unit| service_name(unit) && matches_service(&self.restart, unit)),
            "pending systemd jobs differ from the transaction"
        );
        Ok(())
    }
}

impl LiveJobs {
    /// Stop the services in `stop`. Returns whether the caller must
    /// journal the jobs again, now that `stopped` holds those services.
    pub(crate) fn stop_removed_units(&mut self) -> Result<bool> {
        if self.stop.is_empty() {
            return Ok(false);
        }
        run_live_job(
            live_systemctl().args(["stop", "--"]).args(&self.stop),
            "stop",
        )?;
        self.mark_stopped();
        Ok(true)
    }

    fn mark_stopped(&mut self) {
        for unit in std::mem::take(&mut self.stop) {
            if !self.stopped.contains(&unit) {
                self.stopped.push(unit);
            }
        }
    }

    /// Start, after an abort restores their unit files, the services that
    /// the aborted transaction stopped or was about to stop. Starting an
    /// active service changes nothing, so a service whose stop the
    /// transaction never journaled as done is covered too.
    pub(crate) fn start_stopped_by(&mut self, aborted: &Self) {
        for unit in aborted.stop.iter().chain(&aborted.stopped) {
            if !self.restart.contains(unit) && !self.start.contains(unit) {
                self.start.push(unit.clone());
            }
        }
    }

    /// The systemctl invocations that follow the file writes, in order.
    fn jobs(&self) -> Vec<(&'static str, Vec<&str>)> {
        let mut jobs = Vec::new();
        if self.reload {
            jobs.push(("daemon-reload", Vec::new()));
        }
        // These units were active before writing files. A failed restart
        // may leave them inactive, so a retry must still attempt to start them.
        for (action, units) in [("restart", &self.restart), ("start", &self.start)] {
            if !units.is_empty() {
                jobs.push((action, units.iter().map(String::as_str).collect()));
            }
        }
        // Triggers ran after the files were written. Like IPS actuators,
        // they refresh or restart only services that are running.
        for (action, units) in [
            ("try-reload-or-restart", &self.trigger_reload),
            ("try-restart", &self.trigger_restart),
        ] {
            if !units.is_empty() {
                jobs.push((action, units.iter().map(String::as_str).collect()));
            }
        }
        jobs
    }

    pub(crate) fn run(&self) -> Result<()> {
        for (action, units) in self.jobs() {
            let mut command = live_systemctl();
            command.arg(action);
            if !units.is_empty() {
                command.arg("--").args(units);
            }
            run_live_job(&mut command, action)?;
        }
        Ok(())
    }
}

fn unit_path(path: &str) -> Option<&str> {
    path.strip_prefix("usr/lib/systemd/system/")
        .or_else(|| path.strip_prefix("etc/systemd/system/"))
}

pub(crate) fn service_name(name: &str) -> bool {
    name.ends_with(".service")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.@:\\-".contains(&c))
}

fn matches_service(services: &BTreeSet<String>, unit: &str) -> bool {
    services.contains(unit)
        || unit
            .split_once('@')
            .is_some_and(|(template, _)| services.contains(&format!("{template}@.service")))
}

fn live_systemctl() -> Command {
    let mut command = Command::new("systemctl");
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .args(["--system", "--no-pager"])
        .stdin(Stdio::null());
    command
}

pub(crate) fn require_luo_systemd() -> Result<()> {
    let output = live_systemctl()
        .args(["show", "--property=Version", "--value"])
        .output()
        .context("checking the running systemd version")?;
    let version = std::str::from_utf8(&output.stdout)?.trim();
    let major = version
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|n| n.parse::<u32>().ok());
    ensure!(
        output.status.success() && major.is_some_and(|n| n >= 261),
        "staged kernel handover requires systemd 261 or newer"
    );
    Ok(())
}

fn live_loginctl() -> Command {
    let mut command = Command::new("loginctl");
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .arg("--no-pager")
        .stdin(Stdio::null());
    command
}

pub(crate) fn arm_finalize_service() -> Result<()> {
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "arming the staged shutdown finalizer requires systemd"
    );
    let unit = "cps-finalize-trial.service";
    run_live_job(
        live_systemctl().args(["start", unit]),
        "starting the staged shutdown finalizer",
    )?;
    let active = live_systemctl()
        .args(["is-active", "--quiet", unit])
        .status()?;
    ensure!(
        active.success(),
        "the staged shutdown finalizer is inactive"
    );
    Ok(())
}

pub(crate) fn arm_staged_handover() -> Result<()> {
    require_luo_systemd()?;
    arm_finalize_service()
}

pub(crate) fn request_reboot() -> Result<()> {
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "automatic reboot requires systemd"
    );
    run_live_job(
        live_systemctl().args(["--no-block", "reboot"]),
        "requesting a system reboot",
    )
}

#[derive(Deserialize)]
struct LoginctlSession {
    session: String,
    #[serde(default)]
    class: Option<String>,
}

fn interactive_session_ids(json: &str) -> Result<Vec<String>> {
    let sessions: Vec<LoginctlSession> =
        serde_json::from_str(json).context("parsing loginctl session list")?;
    Ok(sessions
        .into_iter()
        .filter(|entry| {
            matches!(
                entry.class.as_deref(),
                Some("user" | "user-early" | "user-incomplete")
            )
        })
        .map(|entry| entry.session)
        .collect())
}

fn any_active_session_state(output: &str) -> bool {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .any(|state| state != "closing")
}

/// Whether systemd-logind currently reports any active or online interactive
/// user login sessions (excluding background, greeter, and `systemd --user`
/// manager sessions).
pub(crate) fn has_active_user_sessions() -> Result<bool> {
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "checking active user sessions requires systemd"
    );
    let list = live_loginctl()
        .args(["list-sessions", "--json=short"])
        .output()
        .context("running loginctl list-sessions")?;
    ensure!(
        list.status.success(),
        "loginctl list-sessions failed with {}",
        list.status
    );
    let ids = interactive_session_ids(std::str::from_utf8(&list.stdout)?)?;
    if ids.is_empty() {
        return Ok(false);
    }
    let states = live_loginctl()
        .args(["show-session", "--property=State", "--value", "--"])
        .args(&ids)
        .output()
        .context("running loginctl show-session")?;
    ensure!(
        states.status.success(),
        "loginctl show-session failed with {}",
        states.status
    );
    Ok(any_active_session_state(std::str::from_utf8(
        &states.stdout,
    )?))
}

pub(crate) fn request_staged_handover() -> Result<()> {
    // The kexec verb can autodetect and load a different boot entry. The
    // checked CPS target is loaded by the shutdown finalizer instead.
    run_live_job(
        live_systemctl().args([
            "--no-block",
            "--job-mode=replace-irreversibly",
            "start",
            "kexec.target",
        ]),
        "requesting the systemd kexec shutdown",
    )
}

pub(crate) fn require_boot_health() -> Result<()> {
    for unit in ["cps-boot-health.service", "boot-complete.target"] {
        let status = live_systemctl()
            .args(["is-active", "--quiet", unit])
            .status()
            .with_context(|| format!("checking {unit}"))?;
        ensure!(status.success(), "{unit} has not completed successfully");
    }
    Ok(())
}

/// Start or reset the debounced background re-stage timer if systemd is running
/// and the unit is available. Returns whether the timer was armed.
pub(crate) fn restart_restage_timer() -> bool {
    if !Path::new("/run/systemd/system").is_dir() {
        return false;
    }
    live_systemctl()
        .args(["--no-block", "restart", "cps-restage.timer"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Stop the debounced background re-stage timer if systemd is running.
pub(crate) fn stop_restage_timer() {
    if !Path::new("/run/systemd/system").is_dir() {
        return;
    }
    let _ = live_systemctl()
        .args(["--no-block", "stop", "cps-restage.timer"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn run_live_job(command: &mut Command, action: &str) -> Result<()> {
    const TIMEOUT: Duration = Duration::from_secs(120);
    let mut child = command
        .spawn()
        .with_context(|| format!("running systemd {action}"))?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "live systemd {action} failed with {status}"
            );
            return Ok(());
        }
        if started.elapsed() >= TIMEOUT {
            let _ = child.kill();
            child.wait()?;
            bail!(
                "live systemd {action} did not finish within {} seconds",
                TIMEOUT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services(stop: &[&str], restart: &[&str]) -> LiveServices {
        LiveServices {
            reload: true,
            restart: restart.iter().map(|unit| (*unit).to_owned()).collect(),
            stop: stop.iter().map(|unit| (*unit).to_owned()).collect(),
            trigger_reload: BTreeSet::new(),
            trigger_restart: BTreeSet::new(),
        }
    }

    fn jobs(stop: &[&str], restart: &[&str]) -> LiveJobs {
        LiveJobs {
            reload: true,
            restart: restart.iter().map(|unit| (*unit).to_owned()).collect(),
            stop: stop.iter().map(|unit| (*unit).to_owned()).collect(),
            stopped: Vec::new(),
            start: Vec::new(),
            trigger_reload: Vec::new(),
            trigger_restart: Vec::new(),
        }
    }

    #[test]
    fn an_abort_starts_the_services_that_the_transaction_stopped() -> Result<()> {
        // The transaction removes the units of two running services.
        let forward_services = services(&["app.service", "worker@.service"], &[]);
        let mut forward = jobs(&["app.service", "worker@1.service"], &[]);
        forward_services.check_jobs(&forward)?;
        // Interrupted before the stop was journaled, the abort still
        // starts both: they were running before the transaction.
        let restored = services(&[], &["app.service", "worker@.service", "other.service"]);
        let mut abort = jobs(&[], &["other.service"]);
        abort.start_stopped_by(&forward);
        assert_eq!(abort.start, ["app.service", "worker@1.service"]);
        restored.check_jobs(&abort)?;

        forward.mark_stopped();
        assert!(forward.stop.is_empty());
        assert_eq!(forward.stopped, ["app.service", "worker@1.service"]);
        forward_services.check_jobs(&forward)?;
        let journaled: LiveJobs = serde_json::from_str(&serde_json::to_string(&forward)?)?;
        let mut abort = jobs(&[], &["app.service"]);
        abort.start_stopped_by(&journaled);
        // A service that is active again is restarted rather than started.
        assert_eq!(abort.start, ["worker@1.service"]);
        abort.start_stopped_by(&journaled);
        assert_eq!(abort.start, ["worker@1.service"]);
        restored.check_jobs(&abort)?;
        assert_eq!(
            abort.jobs(),
            [
                ("daemon-reload", vec![]),
                ("restart", vec!["app.service"]),
                ("start", vec!["worker@1.service"]),
            ]
        );
        // The journal accepts only services whose unit files the abort restores.
        assert!(services(&[], &["app.service"]).check_jobs(&abort).is_err());
        assert!(services(&[], &[]).check_jobs(&forward).is_err());
        Ok(())
    }

    #[test]
    fn interactive_session_detection_ignores_manager_greeter_and_closing_sessions() -> Result<()> {
        let json = r#"[
            {"session":"3","uid":1000,"user":"alice","seat":"seat0","class":"user"},
            {"session":"4","uid":1000,"user":"alice","seat":null,"class":"manager"},
            {"session":"5","uid":970,"user":"greetd","seat":"seat0","class":"greeter"},
            {"session":"6","uid":0,"user":"root","seat":null,"class":"background"},
            {"session":"7","uid":1001,"user":"bob","seat":null,"class":"user-early"}
        ]"#;
        assert_eq!(interactive_session_ids(json)?, vec!["3", "7"]);
        assert!(interactive_session_ids("[]")?.is_empty());
        assert!(interactive_session_ids(r#"[{"session":"4","class":"manager"}]"#)?.is_empty());
        assert!(any_active_session_state("active\n"));
        assert!(any_active_session_state("closing\nonline\n"));
        assert!(!any_active_session_state("closing\nclosing\n"));
        assert!(!any_active_session_state(""));
        Ok(())
    }
}
