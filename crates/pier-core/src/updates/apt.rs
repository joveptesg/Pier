//! Parsers for `apt-get -s upgrade` and `apt-cache policy` output (`LC_ALL=C`).
//!
//! `scripts/pier-maintenance.sh` picks packages by the same rules; both sides
//! are tested against the fixtures in `scripts/tests/fixtures`.

/// A pending OS package upgrade.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct OsPackage {
    pub name: String,
    /// Installed version; `None` for a package the upgrade adds (a new kernel).
    pub current: Option<String>,
    pub new: String,
    pub security: bool,
    /// A kernel image: takes effect after a reboot.
    pub kernel: bool,
}

/// Docker's own packages, as Docker and the distributions name them.
pub fn is_docker_package(name: &str) -> bool {
    name.starts_with("docker") || name.starts_with("containerd") || name == "runc"
}

/// Packages whose installation was cut off, from `dpkg-query` lines
/// `status package[:arch]`.
pub fn unfinished_packages(statuses: &str) -> Vec<String> {
    statuses
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(status, _)| {
            ["unpacked", "half-", "triggers-"]
                .iter()
                .any(|s| status.starts_with(s))
        })
        .map(|(_, pkg)| pkg.split(':').next().unwrap_or(pkg).to_string())
        .collect()
}

/// Installed and available version of one package.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Candidate {
    pub installed: String,
    pub candidate: String,
}

/// OS packages from the `Inst` lines of an upgrade simulation. Packages from
/// third-party repositories and Docker's own are left out.
pub fn parse_upgrades(sim: &str) -> Vec<OsPackage> {
    sim.lines().filter_map(parse_inst).collect()
}

/// `Inst curl [8.5.0-1] (8.5.0-2 Ubuntu:24.04/noble-updates [amd64])`
fn parse_inst(line: &str) -> Option<OsPackage> {
    let (head, tail) = line.strip_prefix("Inst ")?.split_once('(')?;
    let (name, rest) = head.split_once(' ')?;
    if is_docker_package(name) {
        return None;
    }
    let from_os = tail.split([' ', ',']).any(|origin| {
        ["Ubuntu:", "Debian:", "Debian-Security:"]
            .iter()
            .any(|os| origin.starts_with(os))
    });
    if !from_os {
        return None;
    }
    Some(OsPackage {
        name: name.into(),
        current: rest
            .trim()
            .strip_prefix('[')
            .and_then(|v| v.split(']').next())
            .map(Into::into),
        new: tail.split_whitespace().next()?.into(),
        security: tail.contains("-security"),
        kernel: name.starts_with("linux-image"),
    })
}

/// Mark packages that have a security release newer than the installed
/// version, even when a later `-updates` release superseded it.
pub fn mark_security(pkgs: &mut [OsPackage], policy: &str) {
    for pkg in pkgs {
        // Versions go from newest to oldest; `***` marks the installed one.
        if policy_block(policy, &pkg.name)
            .take_while(|l| !l.starts_with(" *** "))
            .any(|l| l.contains("-security"))
        {
            pkg.security = true;
        }
    }
}

/// Lines of one package in `apt-cache policy` output, without its header.
fn policy_block<'a>(policy: &'a str, pkg: &str) -> impl Iterator<Item = &'a str> {
    let header = format!("{pkg}:");
    policy
        .lines()
        .skip_while(move |l| *l != header)
        .skip(1)
        .take_while(|l| l.starts_with(' '))
}

/// Versions of `pkg` from `apt-cache policy`; `None` when it is not installed.
pub fn parse_policy(policy: &str, pkg: &str) -> Option<Candidate> {
    let field = |name: &str| {
        policy_block(policy, pkg)
            .find_map(|l| l.trim().strip_prefix(name))
            .map(|v| v.trim().to_string())
            .filter(|v| v != "(none)")
    };
    let installed = field("Installed:")?;
    Some(Candidate {
        // No candidate (pinned away) means there is nothing to install.
        candidate: field("Candidate:").unwrap_or_else(|| installed.clone()),
        installed,
    })
}

/// `5:29.10.2-1~ubuntu.24.04~noble` → `29.10.2`.
pub fn upstream_version(deb: &str) -> &str {
    let version = deb.split_once(':').map_or(deb, |(_epoch, v)| v);
    version.split('-').next().unwrap_or(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INST_2604: &str = include_str!("../../../../scripts/tests/fixtures/inst-2604.txt");
    const INST_2404: &str = include_str!("../../../../scripts/tests/fixtures/inst-2404.txt");
    const POLICY: &str = include_str!("../../../../scripts/tests/fixtures/policy-security.txt");

    fn pkg(name: &str) -> OsPackage {
        OsPackage {
            name: name.into(),
            current: Some("1".into()),
            new: "2".into(),
            security: false,
            kernel: false,
        }
    }

    #[test]
    fn ubuntu_2604_lists_17_os_packages() {
        let pkgs = parse_upgrades(INST_2604);
        assert_eq!(pkgs.len(), 17);
        assert!(!pkgs
            .iter()
            .any(|p| p.name.starts_with("docker") || p.name.starts_with("containerd")));
        assert_eq!(
            pkgs[0],
            OsPackage {
                name: "base-files".into(),
                current: Some("14ubuntu6.2".into()),
                new: "14ubuntu6.3".into(),
                security: false,
                kernel: false,
            }
        );
    }

    #[test]
    fn third_party_repo_is_skipped() {
        let pkgs = parse_upgrades(INST_2404);
        assert_eq!(pkgs.len(), 6);
        assert!(!pkgs.iter().any(|p| p.name == "foo"));
        assert!(pkgs.iter().all(|p| p.security));
    }

    #[test]
    fn new_kernel_has_no_current() {
        let pkgs = parse_upgrades(
            "Inst linux-image-6.8.0-90-generic (6.8.0-90.91 Ubuntu:24.04/noble-updates, \
             Ubuntu:24.04/noble-security [amd64])",
        );
        assert_eq!(
            pkgs,
            [OsPackage {
                name: "linux-image-6.8.0-90-generic".into(),
                current: None,
                new: "6.8.0-90.91".into(),
                security: true,
                kernel: true,
            }]
        );
    }

    #[test]
    fn debian_repositories_count_as_os() {
        let pkgs = parse_upgrades(
            "Inst curl [8.14.1-2] (8.14.1-2+deb13u1 Debian:13.2/stable [amd64])\n\
             Inst sudo [1.9.16p2-3] (1.9.16p2-3+deb13u1 Debian-Security:13/stable-security [amd64])",
        );
        assert_eq!(pkgs.len(), 2);
        assert!(!pkgs[0].security);
        assert!(pkgs[1].security);
    }

    #[test]
    fn security_fix_behind_newer_update_is_marked() {
        let mut pkgs = [pkg("openssl")];
        mark_security(&mut pkgs, POLICY);
        assert!(pkgs[0].security);
    }

    #[test]
    fn installed_security_version_is_not_marked() {
        let mut pkgs = [pkg("git")];
        mark_security(&mut pkgs, POLICY);
        assert!(!pkgs[0].security);
    }

    #[test]
    fn cut_off_packages_are_found() {
        let statuses = "installed bash\nhalf-configured docker-ce\nunpacked libc6:amd64\n\
                        config-files linux-image-1\ntriggers-pending man-db\nhalf-installed runc\n\
                        not-installed vim\n";
        assert_eq!(
            unfinished_packages(statuses),
            ["docker-ce", "libc6", "man-db", "runc"]
        );
        assert!(unfinished_packages("installed bash\n").is_empty());
    }

    #[test]
    fn docker_candidate() {
        let c = parse_policy(POLICY, "docker-ce").expect("docker-ce is installed");
        assert_eq!(upstream_version(&c.installed), "29.10.0");
        assert_eq!(upstream_version(&c.candidate), "29.10.2");
        assert_eq!(parse_policy(POLICY, "docker.io"), None);
        assert_eq!(parse_policy(POLICY, "absent"), None);
    }
}
