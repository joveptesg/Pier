//! Image pulls a person can follow in a deploy log.
//!
//! `docker compose up` reports a pull as one line per layer per tick
//! (`03e7aa2637ca Downloading 7.34MB`, dozens of times), with no size or
//! percentage for the image as a whole. Before `compose up`, Pier pulls the
//! images itself through the Docker API and writes a few lines per image in
//! the style of wget:
//!
//! ```text
//! Pulling postgres:18-alpine
//! postgres:18-alpine   --%[                    ]  6.3MB  6.1MB/s  layers 1/9
//! postgres:18-alpine   40%[=======>            ]  22.0MB/55.0MB  9.6MB/s
//! postgres:18-alpine  100%[====================]  55.0MB in 5.8s (9.5MB/s)
//! postgres:18-alpine: pulled in 7.1s (8 new layers, 1 already present)
//! ```
//!
//! The percentage is printed only while it is honest: Docker reports a layer's
//! size once that layer starts downloading, so until every unfinished layer has
//! started the total is unknown and the line shows `--%`.
//!
//! None of this can fail a deploy. When Pier cannot list or pull an image it
//! says so in one line and `docker compose up` pulls it, as it always did.

use std::path::Path;
use std::time::{Duration, Instant};

use bollard::auth::DockerCredentials;
use bollard::models::CreateImageInfo;
use bollard::query_parameters::CreateImageOptions;
use bollard::Docker;
use futures_util::StreamExt;

use crate::config::PierConfig;
use crate::docker::auth::parse_registry_host;
use crate::docker::compose::ComposeAuth;

/// No event from the daemon for this long means the pull is stuck. Docker
/// reports download and extraction progress several times a second, so a
/// live pull never goes quiet this long. Compose then gets its own try.
const PULL_STALL: Duration = Duration::from_secs(2 * 60);

/// Width of the `[====>   ]` bar.
const BAR_WIDTH: usize = 20;

/// One image a stack needs.
#[derive(Debug, PartialEq)]
pub(crate) struct PullTarget {
    pub image: String,
    pub platform: Option<String>,
    /// Pull even when the image is already on the host.
    pub always: bool,
}

/// Images to pull, from `docker compose config --format json`.
///
/// Services with `build:` are left to compose, and so are those whose
/// `pull_policy` is `never` or `build`. `pull_policy: always`, or
/// `force_always` for `up --pull always`, pulls even a present image.
/// `None` when the output is not what compose normally prints.
pub(crate) fn targets_from_config(json: &str, force_always: bool) -> Option<Vec<PullTarget>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let services = v.get("services")?.as_object()?;
    let mut out: Vec<PullTarget> = Vec::new();
    for svc in services.values() {
        if svc.get("build").is_some_and(|b| !b.is_null()) {
            continue;
        }
        let Some(image) = svc
            .get("image")
            .and_then(|i| i.as_str())
            .map(str::trim)
            .filter(|i| !i.is_empty())
        else {
            continue;
        };
        let policy = svc
            .get("pull_policy")
            .and_then(|p| p.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let always = match policy.as_str() {
            "never" | "build" => continue,
            "always" => true,
            _ => force_always,
        };
        let platform = svc
            .get("platform")
            .and_then(|p| p.as_str())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        match out
            .iter_mut()
            .find(|t| t.image == image && t.platform == platform)
        {
            Some(existing) => existing.always |= always,
            None => out.push(PullTarget {
                image: image.to_string(),
                platform,
                always,
            }),
        }
    }
    Some(out)
}

/// Split an image reference into the `fromImage` and `tag` the pull API takes.
///
/// A reference without a tag gets `latest`: with an empty `tag` the API pulls
/// every tag of the repository. A digest goes in `tag`, as the docker CLI does.
pub(crate) fn split_reference(image: &str) -> (String, String) {
    fn without_tag(name: &str) -> &str {
        let start = name.rfind('/').map_or(0, |i| i + 1);
        match name[start..].rfind(':') {
            Some(i) => &name[..start + i],
            None => name,
        }
    }
    if let Some((name, digest)) = image.split_once('@') {
        return (without_tag(name).to_string(), digest.to_string());
    }
    let name = without_tag(image);
    if name.len() == image.len() {
        (image.to_string(), "latest".to_string())
    } else {
        (name.to_string(), image[name.len() + 1..].to_string())
    }
}

/// A per-layer line of `docker compose up` pull output.
///
/// Matches `03e7aa2637ca Downloading 7.34MB` and the older
/// `⠿ 03e7aa2637ca Pull complete`. Image-level lines (`Image x Pulling`,
/// `Image x Pulled`) and everything else stay.
pub(crate) fn is_layer_noise(line: &str) -> bool {
    const STATUSES: [&str; 9] = [
        "Pulling fs layer",
        "Waiting",
        "Downloading",
        "Verifying Checksum",
        "Download complete",
        "Extracting",
        "Pull complete",
        "Already exists",
        "Retrying",
    ];
    let mut rest = line.trim_start();
    // An optional spinner or check mark in front of the layer id.
    if let Some((first, tail)) = rest.split_once(' ') {
        if !first.is_empty() && !first.chars().any(|c| c.is_ascii_alphanumeric()) {
            rest = tail.trim_start();
        }
    }
    let Some((id, status)) = rest.split_once(' ') else {
        return false;
    };
    let is_layer_id = id.len() == 12
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    is_layer_id && STATUSES.iter().any(|s| status.trim_start().starts_with(s))
}

/// `55.0MB`, decimal units like Docker's own output.
fn human_bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1e9 {
        format!("{:.2}GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1}MB", n / 1e6)
    } else {
        format!("{:.1}kB", n / 1e3)
    }
}

fn bar(pct: u32) -> String {
    let filled = (pct.min(100) as usize * BAR_WIDTH) / 100;
    if filled >= BAR_WIDTH {
        return "=".repeat(BAR_WIDTH);
    }
    let mut s = String::with_capacity(BAR_WIDTH);
    if filled > 0 {
        s.push_str(&"=".repeat(filled - 1));
        s.push('>');
    }
    s.push_str(&" ".repeat(BAR_WIDTH - s.len()));
    s
}

fn seconds(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

#[derive(Default)]
struct Layer {
    current: u64,
    total: Option<u64>,
    /// Downloaded (or found on the host): its bytes will not change.
    done: bool,
    /// Already on the host before this pull.
    present: bool,
}

/// Turns the daemon's per-layer events into a few lines per image.
///
/// Time comes in as an argument so the line logic can be tested without
/// sleeping.
pub(crate) struct PullProgress {
    image: String,
    layers: Vec<(String, Layer)>,
    download_started: Option<Duration>,
    last_emit: Option<Duration>,
    last_pct: Option<u32>,
    full_line_done: bool,
    up_to_date: bool,
}

impl PullProgress {
    pub(crate) fn new(image: &str) -> Self {
        Self {
            image: image.to_string(),
            layers: Vec::new(),
            download_started: None,
            last_emit: None,
            last_pct: None,
            full_line_done: false,
            up_to_date: false,
        }
    }

    fn layer(&mut self, id: &str) -> &mut Layer {
        let idx = match self.layers.iter().position(|(l, _)| l == id) {
            Some(i) => i,
            None => {
                self.layers.push((id.to_string(), Layer::default()));
                self.layers.len() - 1
            }
        };
        &mut self.layers[idx].1
    }

    fn known(&self, id: &str) -> bool {
        self.layers.iter().any(|(l, _)| l == id)
    }

    /// Take one event from the daemon.
    pub(crate) fn update(&mut self, info: &CreateImageInfo, now: Duration) {
        let status = info.status.as_deref().unwrap_or("");
        if status.contains("Image is up to date") {
            self.up_to_date = true;
        }
        let Some(id) = info.id.as_deref() else {
            return;
        };
        // `Pulling from library/x` carries the tag as its id, not a layer.
        if status.starts_with("Pulling from") {
            return;
        }
        let detail = info.progress_detail.as_ref();
        match status {
            "Pulling fs layer" | "Waiting" => {
                self.layer(id);
            }
            "Already exists" => {
                let l = self.layer(id);
                l.present = true;
                l.done = true;
            }
            "Downloading" => {
                self.download_started.get_or_insert(now);
                let l = self.layer(id);
                if let Some(d) = detail {
                    if let Some(c) = d.current.filter(|c| *c >= 0) {
                        l.current = l.current.max(c as u64);
                    }
                    if let Some(t) = d.total.filter(|t| *t > 0) {
                        l.total = Some(t as u64);
                    }
                }
            }
            // The image store also reports its manifest and config blobs as
            // "Download complete"; only ids seen as layers count.
            "Download complete" | "Verifying Checksum" | "Extracting" | "Pull complete"
                if self.known(id) =>
            {
                let l = self.layer(id);
                if status != "Verifying Checksum" {
                    l.done = true;
                    if let Some(t) = l.total {
                        l.current = t;
                    }
                }
            }
            _ => {}
        }
    }

    fn downloaded(&self) -> u64 {
        self.layers
            .iter()
            .filter(|(_, l)| !l.present)
            .map(|(_, l)| l.current)
            .sum()
    }

    /// Whole-image percentage, when every unfinished layer has a known size.
    fn percent(&self) -> Option<(u32, u64)> {
        let mut total = 0u64;
        for (_, l) in &self.layers {
            if l.present {
                continue;
            }
            match l.total {
                Some(t) => total += t,
                None if l.done => {}
                None => return None,
            }
        }
        if total == 0 {
            return None;
        }
        let done: u64 = self
            .layers
            .iter()
            .filter(|(_, l)| !l.present && l.total.is_some())
            .map(|(_, l)| l.current)
            .sum();
        Some((((done.min(total) * 100) / total) as u32, total))
    }

    fn all_downloaded(&self) -> bool {
        !self.layers.is_empty() && self.layers.iter().all(|(_, l)| l.done)
    }

    fn speed(&self, now: Duration) -> Option<String> {
        let started = self.download_started?;
        let secs = now.checked_sub(started)?.as_secs_f64();
        if secs < 0.5 {
            return None;
        }
        Some(format!(
            "{}/s",
            human_bytes((self.downloaded() as f64 / secs) as u64)
        ))
    }

    /// A progress line, when one is due.
    ///
    /// At most one a second; with a known total only after a 5-point step,
    /// without one every 5 seconds. The 100% line comes once, as soon as
    /// every layer is downloaded.
    pub(crate) fn tick(&mut self, now: Duration) -> Option<String> {
        if self.full_line_done || self.download_started.is_none() {
            return None;
        }
        let downloaded = self.downloaded();
        if self.all_downloaded() {
            self.full_line_done = true;
            if downloaded == 0 {
                return None;
            }
            let took = now.saturating_sub(self.download_started.unwrap_or(now));
            let speed = if took.as_secs_f64() >= 0.5 {
                format!(
                    " ({}/s)",
                    human_bytes((downloaded as f64 / took.as_secs_f64()) as u64)
                )
            } else {
                String::new()
            };
            return Some(format!(
                "{}  100%[{}]  {} in {}{speed}",
                self.image,
                bar(100),
                human_bytes(downloaded),
                seconds(took)
            ));
        }
        if self
            .last_emit
            .is_some_and(|t| now.saturating_sub(t) < Duration::from_secs(1))
        {
            return None;
        }
        let speed = self
            .speed(now)
            .map(|s| format!("  {s}"))
            .unwrap_or_default();
        let line = match self.percent() {
            Some((pct, total)) => {
                if self.last_pct.is_some_and(|last| pct < last + 5) {
                    return None;
                }
                self.last_pct = Some(pct);
                format!(
                    "{}  {pct:>3}%[{}]  {}/{}{speed}",
                    self.image,
                    bar(pct),
                    human_bytes(downloaded),
                    human_bytes(total)
                )
            }
            None => {
                if self
                    .last_emit
                    .is_some_and(|t| now.saturating_sub(t) < Duration::from_secs(5))
                {
                    return None;
                }
                let done = self
                    .layers
                    .iter()
                    .filter(|(_, l)| l.done && !l.present)
                    .count();
                let new = self.layers.iter().filter(|(_, l)| !l.present).count();
                format!(
                    "{}   --%[{}]  {}{speed}  layers {done}/{new}",
                    self.image,
                    bar(0),
                    human_bytes(downloaded)
                )
            }
        };
        self.last_emit = Some(now);
        Some(line)
    }

    /// The closing line of a successful pull.
    pub(crate) fn summary(&self, now: Duration) -> String {
        let new = self.layers.iter().filter(|(_, l)| !l.present).count();
        let present = self.layers.len() - new;
        if self.up_to_date || new == 0 {
            return format!("{}: up to date", self.image);
        }
        let word = if new == 1 { "layer" } else { "layers" };
        let layers = match present {
            0 => format!("{new} {word}"),
            p => format!("{new} new {word}, {p} already present"),
        };
        format!("{}: pulled in {} ({layers})", self.image, seconds(now))
    }
}

/// Credentials for `image` from the map handed to compose.
fn credentials_for(auth: &ComposeAuth, image: &str) -> Option<DockerCredentials> {
    let map = auth.as_ref()?;
    let host = parse_registry_host(image);
    if let Some(c) = map.get(&host) {
        return Some(c.clone());
    }
    if host == "docker.io" {
        for alias in [
            "index.docker.io",
            "registry-1.docker.io",
            "https://index.docker.io/v1/",
        ] {
            if let Some(c) = map.get(alias) {
                return Some(c.clone());
            }
        }
    }
    None
}

fn docker_client(config: &PierConfig) -> Option<Docker> {
    match &config.docker_host {
        Some(host) => {
            Docker::connect_with_http(host, 120, super::version_check::PINNED_API_VERSION).ok()
        }
        None => Docker::connect_with_local_defaults().ok(),
    }
}

/// Pull one image, writing progress lines to `emit`.
async fn pull_one(
    docker: &Docker,
    target: &PullTarget,
    creds: Option<DockerCredentials>,
    emit: &mut (dyn FnMut(String) + Send),
) -> anyhow::Result<()> {
    let (from_image, tag) = split_reference(&target.image);
    let opts = CreateImageOptions {
        from_image: Some(from_image),
        tag: Some(tag),
        platform: target.platform.clone().unwrap_or_default(),
        ..Default::default()
    };
    let started = Instant::now();
    let mut progress = PullProgress::new(&target.image);
    let mut stream = docker.create_image(Some(opts), None, creds);
    loop {
        match tokio::time::timeout(PULL_STALL, stream.next()).await {
            Ok(Some(Ok(info))) => {
                let now = started.elapsed();
                progress.update(&info, now);
                if let Some(line) = progress.tick(now) {
                    emit(line);
                }
            }
            Ok(Some(Err(e))) => anyhow::bail!("{e}"),
            Ok(None) => break,
            Err(_) => anyhow::bail!("no progress for {} minutes", PULL_STALL.as_secs() / 60),
        }
    }
    let now = started.elapsed();
    if let Some(line) = progress.tick(now) {
        emit(line);
    }
    emit(progress.summary(now));
    Ok(())
}

/// Pull the images a compose stack needs before `docker compose up` runs.
///
/// `compose_args` are the `-p`/`-f` arguments the caller's `up` uses, run in
/// `stack_dir`, so `config` resolves the same file, `.env` and project.
/// Returns `true` when every image is on the host afterwards; the caller then
/// drops compose's per-layer lines, which can only repeat what was shown here.
pub(crate) async fn prepull(
    config: &PierConfig,
    stack_dir: &Path,
    compose_args: &[&str],
    auth: &ComposeAuth,
    force_always: bool,
    emit: &mut (dyn FnMut(String) + Send),
) -> bool {
    let output = tokio::process::Command::new("docker")
        .arg("compose")
        .args(compose_args)
        .args(["config", "--format", "json"])
        .current_dir(stack_dir)
        .output()
        .await;
    let targets = match output {
        Ok(o) if o.status.success() => {
            targets_from_config(&String::from_utf8_lossy(&o.stdout), force_always)
        }
        _ => None,
    };
    let Some(targets) = targets else {
        return false;
    };
    if targets.is_empty() {
        return true;
    }
    let Some(docker) = docker_client(config) else {
        return false;
    };

    let mut all_ok = true;
    for target in &targets {
        if !target.always
            && docker
                .inspect_image(
                    &target.image,
                    None::<bollard::query_parameters::InspectImageOptions>,
                )
                .await
                .is_ok()
        {
            continue;
        }
        emit(format!("Pulling {}", target.image));
        let creds = credentials_for(auth, &target.image);
        if let Err(e) = pull_one(&docker, target, creds, emit).await {
            all_ok = false;
            emit(format!(
                "{}: Pier could not pull it ({e}); docker compose will try",
                target.image
            ));
        }
    }
    all_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(jsonl: &str) -> Vec<CreateImageInfo> {
        jsonl
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn run(jsonl: &str, step: Duration) -> (Vec<String>, PullProgress, Duration) {
        let mut p = PullProgress::new("img:1");
        let mut lines = Vec::new();
        let mut now = Duration::ZERO;
        for e in events(jsonl) {
            now += step;
            p.update(&e, now);
            if let Some(l) = p.tick(now) {
                lines.push(l);
            }
        }
        (lines, p, now)
    }

    #[test]
    fn targets_skip_builds_and_never_policies() {
        let json = r#"{"services":{
            "a":{"image":"redis:7-alpine"},
            "b":{"build":{"context":"."},"image":"me/app"},
            "c":{"image":"nginx","pull_policy":"never"},
            "d":{"image":"postgres:18","pull_policy":"always","platform":"linux/amd64"},
            "e":{"image":"redis:7-alpine"},
            "f":{"command":["sleep","1"]}
        }}"#;
        let t = targets_from_config(json, false).unwrap();
        assert_eq!(
            t,
            vec![
                PullTarget {
                    image: "redis:7-alpine".into(),
                    platform: None,
                    always: false
                },
                PullTarget {
                    image: "postgres:18".into(),
                    platform: Some("linux/amd64".into()),
                    always: true
                },
            ]
        );
        assert!(targets_from_config(json, true).unwrap()[0].always);
        assert!(targets_from_config("not json", false).is_none());
        assert!(targets_from_config("{}", false).is_none());
    }

    #[test]
    fn references_split_into_name_and_tag() {
        let s = |i: &str| split_reference(i);
        assert_eq!(s("alpine"), ("alpine".into(), "latest".into()));
        assert_eq!(s("alpine:3.20"), ("alpine".into(), "3.20".into()));
        assert_eq!(
            s("localhost:5000/team/app"),
            ("localhost:5000/team/app".into(), "latest".into())
        );
        assert_eq!(
            s("localhost:5000/team/app:v2"),
            ("localhost:5000/team/app".into(), "v2".into())
        );
        assert_eq!(
            s("nginx:1.27@sha256:abc"),
            ("nginx".into(), "sha256:abc".into())
        );
        assert_eq!(
            s("ghcr.io/o/r@sha256:abc"),
            ("ghcr.io/o/r".into(), "sha256:abc".into())
        );
    }

    #[test]
    fn layer_noise_is_recognised() {
        for l in [
            " 03e7aa2637ca Downloading 7.34MB",
            " 25f1d6b1951a Pulling fs layer 0B",
            "25f1d6b1951a Pull complete",
            " ⠿ 25f1d6b1951a Extracting [==>  ] 1MB/3MB",
            "   3a3f12e5a2a1 Already exists",
            " 25f1d6b1951a Waiting",
        ] {
            assert!(is_layer_noise(l), "{l}");
        }
        for l in [
            " Image alpine:3.20 Pulling ",
            " Image alpine:3.20 Pulled ",
            " Container pier-x-web-1 Started",
            "Error response from daemon: pull access denied",
            " 25F1D6B1951A Downloading 1MB",
            " deadbeef Downloading 1MB",
            "",
        ] {
            assert!(!is_layer_noise(l), "{l}");
        }
    }

    #[test]
    fn bar_and_sizes_read_like_wget() {
        assert_eq!(bar(0), " ".repeat(20));
        assert_eq!(bar(35), "======>             ");
        assert_eq!(bar(100), "=".repeat(20));
        assert_eq!(human_bytes(55_030_000), "55.0MB");
        assert_eq!(human_bytes(900), "0.9kB");
        assert_eq!(human_bytes(1_250_000_000), "1.25GB");
    }

    /// Captured from Docker 29 (containerd image store) pulling alpine:3.20.
    const ALPINE: &str = r#"
{"status":"Pulling from library/alpine","id":"3.20"}
{"status":"Pulling fs layer","progressDetail":{},"id":"25f1d6b1951a"}
{"status":"Downloading","progressDetail":{"current":1048576,"total":3630321},"id":"25f1d6b1951a"}
{"status":"Downloading","progressDetail":{"current":2097152,"total":3630321},"id":"25f1d6b1951a"}
{"status":"Download complete","progressDetail":{"hidecounts":true},"id":"3a030ca3f633"}
{"status":"Download complete","progressDetail":{"hidecounts":true},"id":"d4050d56ebf2"}
{"status":"Download complete","progressDetail":{"hidecounts":true},"id":"25f1d6b1951a"}
{"status":"Extracting","progressDetail":{"current":1,"units":"s"},"id":"25f1d6b1951a"}
{"status":"Pull complete","progressDetail":{"hidecounts":true},"id":"25f1d6b1951a"}
{"status":"Digest: sha256:d9e8"}
{"status":"Status: Downloaded newer image for alpine:3.20"}
"#;

    #[test]
    fn containerd_pull_reports_percent_and_summary() {
        let (lines, p, now) = run(ALPINE, Duration::from_millis(1100));
        assert_eq!(
            lines,
            vec![
                "img:1   28%[====>               ]  1.0MB/3.6MB".to_string(),
                "img:1   57%[==========>         ]  2.1MB/3.6MB  1.9MB/s".to_string(),
                "img:1  100%[====================]  3.6MB in 4.4s (825.1kB/s)".to_string(),
            ]
        );
        // The manifest and config blobs are not counted as layers.
        assert_eq!(p.summary(now), "img:1: pulled in 12.1s (1 layer)");
    }

    #[test]
    fn unknown_total_prints_dashes_until_every_layer_has_a_size() {
        let jsonl = r#"
{"status":"Pulling fs layer","progressDetail":{},"id":"aaaaaaaaaaa1"}
{"status":"Pulling fs layer","progressDetail":{},"id":"aaaaaaaaaaa2"}
{"status":"Already exists","progressDetail":{},"id":"aaaaaaaaaaa3"}
{"status":"Downloading","progressDetail":{"current":5000000,"total":10000000},"id":"aaaaaaaaaaa1"}
{"status":"Downloading","progressDetail":{"current":6000000,"total":10000000},"id":"aaaaaaaaaaa1"}
{"status":"Downloading","progressDetail":{"current":1000000,"total":2000000},"id":"aaaaaaaaaaa2"}
{"status":"Download complete","progressDetail":{},"id":"aaaaaaaaaaa1"}
{"status":"Download complete","progressDetail":{},"id":"aaaaaaaaaaa2"}
{"status":"Pull complete","progressDetail":{},"id":"aaaaaaaaaaa1"}
"#;
        let (lines, p, now) = run(jsonl, Duration::from_secs(6));
        assert_eq!(
            lines[0],
            "img:1   --%[                    ]  5.0MB  layers 0/2"
        );
        assert!(lines[1].starts_with("img:1   --%"), "{}", lines[1]);
        assert!(
            lines[2].starts_with("img:1   58%[==========>"),
            "{}",
            lines[2]
        );
        assert!(lines[3].starts_with("img:1   91%"), "{}", lines[3]);
        assert!(lines[4].starts_with("img:1  100%"), "{}", lines[4]);
        assert_eq!(lines.len(), 5);
        assert_eq!(
            p.summary(now),
            "img:1: pulled in 54.0s (2 new layers, 1 already present)"
        );
    }

    #[test]
    fn percent_lines_need_a_five_point_step() {
        let mut jsonl = String::from(
            r#"{"status":"Pulling fs layer","progressDetail":{},"id":"bbbbbbbbbbbb"}"#,
        );
        for i in 1..=99 {
            jsonl.push('\n');
            jsonl.push_str(&format!(
                r#"{{"status":"Downloading","progressDetail":{{"current":{},"total":100000000}},"id":"bbbbbbbbbbbb"}}"#,
                i * 1_000_000
            ));
        }
        jsonl.push_str("\n{\"status\":\"Download complete\",\"id\":\"bbbbbbbbbbbb\"}");
        let (lines, _, _) = run(&jsonl, Duration::from_secs(2));
        // 1%, then every 5 points from 6% up to 96%, then the 100% line.
        assert_eq!(lines.len(), 21, "{lines:#?}");
        assert!(lines.last().unwrap().contains("100%"));
    }

    #[test]
    fn present_image_is_up_to_date() {
        let jsonl = r#"
{"status":"Pulling from library/alpine","id":"3.20"}
{"status":"Digest: sha256:d9e8"}
{"status":"Status: Image is up to date for alpine:3.20"}
"#;
        let (lines, p, now) = run(jsonl, Duration::from_secs(1));
        assert!(lines.is_empty());
        assert_eq!(p.summary(now), "img:1: up to date");
    }

    #[test]
    fn hub_credentials_are_found_under_any_alias() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "https://index.docker.io/v1/".to_string(),
            DockerCredentials {
                username: Some("u".into()),
                ..Default::default()
            },
        );
        let auth: ComposeAuth = Some(map);
        assert!(credentials_for(&auth, "postgres:18").is_some());
        assert!(credentials_for(&auth, "ghcr.io/o/r").is_none());
        assert!(credentials_for(&None, "postgres:18").is_none());
    }
}
