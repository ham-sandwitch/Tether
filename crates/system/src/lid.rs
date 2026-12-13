//! Using a Mac laptop with its lid closed.
//!
//! macOS sleeps when the lid shuts unless a real monitor and power are
//! connected. Power assertions (what [`crate::keep_awake`] and `caffeinate`
//! use) only stop *idle* sleep, not lid-close sleep. The one switch that
//! does is `pmset -a disablesleep 1`, which needs root. Turning the feature
//! on installs a sudoers rule, once and with the user's password, that lets
//! this user run exactly `pmset -a disablesleep 0` and `... 1` and nothing
//! else. After that Tether flips the switch on its own.

use anyhow::Result;

/// Whether this computer's lid is closed. Always false without a lid.
pub fn lid_closed() -> bool {
    imp::lid_closed()
}

/// Whether Tether may flip the sleep switch without a password.
pub fn sleep_switch_installed() -> bool {
    imp::installed()
}

/// Ask for an admin password (the standard macOS dialog) and install the
/// rule. Blocks until the dialog is answered.
pub fn install_sleep_switch() -> Result<()> {
    imp::install()
}

/// Stop (or allow again) all system sleep, lid-close sleep included.
pub fn set_sleep_disabled(on: bool) -> Result<()> {
    imp::set(on)
}

/// Whether system sleep is switched off right now (`pmset -g` SleepDisabled).
pub fn sleep_disabled() -> bool {
    imp::disabled()
}

#[cfg(target_os = "macos")]
mod imp {
    use anyhow::{bail, Context, Result};
    use std::process::{Command, Stdio};

    const RULE_PATH: &str = "/etc/sudoers.d/tether-lid";
    const PMSET: &str = "/usr/bin/pmset";

    pub fn lid_closed() -> bool {
        // IOPMrootDomain's AppleClamshellState; missing on Macs without a lid.
        let out = Command::new("/usr/sbin/ioreg").args(["-r", "-k", "AppleClamshellState", "-d", "1"]).output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout).lines().any(|l| l.contains("\"AppleClamshellState\" = Yes")),
            Err(e) => {
                tracing::debug!("ioreg failed: {e}");
                false
            }
        }
    }

    /// What the rule lets the user run without a password.
    fn allowed() -> String {
        format!("NOPASSWD: {PMSET} -a disablesleep 0, {PMSET} -a disablesleep 1")
    }

    pub fn installed() -> bool {
        // List the user's rules and look for ours; -n never prompts. Asking
        // about the one command (`sudo -n -l pmset ...`) isn't enough: once
        // any other app has a no-password rule, it says yes to everything an
        // administrator could run *with* a password.
        Command::new("/usr/bin/sudo")
            .args(["-n", "-l"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| o.status.success() && lists_rule(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(false)
    }

    fn lists_rule(listing: &str) -> bool {
        // sudo wraps long rules over several lines.
        let one_line = listing.split_whitespace().collect::<Vec<_>>().join(" ");
        one_line.contains(&allowed())
    }

    fn user() -> Result<String> {
        let out = Command::new("/usr/bin/id").arg("-un").output().context("finding the user name")?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // Only plain names go into the rule, so nothing in it needs quoting.
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            bail!("unexpected user name {name:?}");
        }
        Ok(name)
    }

    pub fn install() -> Result<()> {
        let rule = format!("{} ALL=(root) {}", user()?, allowed());
        // Written and checked as root, under a name with a dot (sudo skips
        // those), then moved into place, so a bad rule never goes live and
        // nothing the user can write is trusted on the way.
        let tmp = format!("{RULE_PATH}.new");
        let script = format!(
            "/bin/mkdir -p /etc/sudoers.d && /usr/bin/printf '%s\\n' '{rule}' > {tmp} && /usr/sbin/chown root:wheel {tmp} && /bin/chmod 0440 {tmp} && /usr/sbin/visudo -cf {tmp} && /bin/mv -f {tmp} {RULE_PATH}"
        );
        // AppleScript string: escape backslashes and quotes.
        let script = script.replace('\\', "\\\\").replace('"', "\\\"");
        let apple = format!(
            "do shell script \"{script}\" with prompt \"Tether needs your password once so it can keep this Mac awake with the lid closed.\" with administrator privileges"
        );
        let out = Command::new("/usr/bin/osascript").args(["-e", &apple]).output().context("running osascript")?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr);
            if msg.contains("-128") {
                bail!("cancelled");
            }
            bail!("could not install: {}", msg.trim());
        }
        if !installed() {
            bail!("installed, but sudo still asks for a password");
        }
        Ok(())
    }

    pub fn set(on: bool) -> Result<()> {
        let status = Command::new("/usr/bin/sudo")
            .args(["-n", PMSET, "-a", "disablesleep", if on { "1" } else { "0" }])
            .stdin(Stdio::null())
            .status()
            .context("running pmset")?;
        if !status.success() {
            bail!("pmset disablesleep failed ({status}); turn the lid setting off and on again to reinstall");
        }
        tracing::info!(on, "lid-close sleep switch set");
        Ok(())
    }

    pub fn disabled() -> bool {
        Command::new(PMSET)
            .arg("-g")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split_whitespace().collect::<Vec<_>>() == ["SleepDisabled", "1"]))
            .unwrap_or(false)
    }

    #[cfg(test)]
    mod tests {
        use super::lists_rule;

        #[test]
        fn only_our_rule_counts_as_installed() {
            let other = "User a may run the following commands on mac:\n    (ALL) ALL\n    (root) NOPASSWD: /usr/local/x/smc -k CH0B -w 02\n";
            assert!(!lists_rule(other));
            let ours = format!("{other}    (root) NOPASSWD: /usr/bin/pmset -a disablesleep 0,\n        /usr/bin/pmset -a disablesleep 1\n");
            assert!(lists_rule(&ours));
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use anyhow::{bail, Result};

    pub fn lid_closed() -> bool {
        false
    }
    pub fn installed() -> bool {
        false
    }
    pub fn install() -> Result<()> {
        bail!("only on a Mac")
    }
    pub fn set(_on: bool) -> Result<()> {
        bail!("only on a Mac")
    }
    pub fn disabled() -> bool {
        false
    }
}
