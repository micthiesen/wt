//! `cargo xtask release <version>`: cut a release on this Mac.
//!
//! Nothing here waits on a hosted macOS runner: they queue for 5 to 25 minutes
//! a job, and GitHub cancels a job no runner picks up. Nothing withdraws a
//! release after it is published either: a hosted check also fails on GitHub
//! errors that say nothing about the assets.
//!
//! A pushed tag is never moved or deleted. A fault in the release commit is
//! fixed on `main` and released as the next version.

use std::{
    fmt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::Instant,
};

use anyhow::{Context, Result, bail};

const USAGE: &str = "usage: cargo xtask release <X.Y.Z> --subject TITLE --highlight TEXT [--highlight TEXT ...] [--dry-run]";

/// Where the board's "What's new" and each GitHub release read their notes.
const NOTES: &str = "releases.toml";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut next = || -> Option<u64> {
            let part = parts.next()?;
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let version = Self(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    version: Version,
    subject: String,
    highlights: Vec<String>,
    dry_run: bool,
}

pub fn parse(args: &[String]) -> Result<Options> {
    let mut version = None;
    let mut subject = None;
    let mut highlights = Vec::new();
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--subject" => {
                let text = iter.next().context("--subject requires text")?.trim();
                if text.is_empty() || text.contains('\n') {
                    bail!("--subject is one line of text");
                }
                subject = Some(text.to_owned());
            }
            "--highlight" => {
                let text = iter.next().context("--highlight requires text")?.trim();
                highlights.push(text.to_owned());
            }
            other if version.is_none() && !other.starts_with('-') => {
                version = Some(
                    Version::parse(other)
                        .with_context(|| format!("{other:?} is not a version X.Y.Z"))?,
                );
            }
            other => bail!("unexpected argument {other:?}\n{USAGE}"),
        }
    }
    Ok(Options {
        version: version.context(USAGE)?,
        subject: subject.with_context(|| {
            format!("--subject names the release in {NOTES} and on GitHub\n{USAGE}")
        })?,
        highlights,
        dry_run,
    })
}

/// The release's notes entry, refused before anything changes when it
/// would not read well on the board or on GitHub.
fn notes_entry(options: &Options, date: &str) -> Result<wt_core::releases::Release> {
    let version = options.version;
    let entry = wt_core::releases::Release {
        version: wt_core::releases::Version(version.0, version.1, version.2),
        date: date.to_owned(),
        title: options.subject.clone(),
        highlights: options.highlights.clone(),
    };
    let problems = wt_core::releases::problems_with_new(&entry);
    if !problems.is_empty() {
        bail!(
            "refusing the notes for v{version}:\n  - {}",
            problems.join("\n  - ")
        );
    }
    Ok(entry)
}

/// The notes file with `entry` added above the newest release, checked
/// whole so a release never ships notes the board cannot read.
fn with_entry(notes: &str, entry: &wt_core::releases::Release) -> Result<String> {
    let quoted = |text: &str| toml::Value::String(text.to_owned()).to_string();
    let mut block = format!(
        "[[release]]\nversion = \"{}\"\ndate = {}\ntitle = {}\nhighlights = [\n",
        entry.version,
        quoted(&entry.date),
        quoted(&entry.title)
    );
    for highlight in &entry.highlights {
        block.push_str(&format!("  {},\n", quoted(highlight)));
    }
    block.push_str("]\n\n");
    let at = notes
        .match_indices("[[release]]")
        .map(|(at, _)| at)
        .find(|&at| at == 0 || notes[..at].ends_with('\n'))
        .unwrap_or(notes.len());
    let mut out = String::with_capacity(notes.len() + block.len());
    out.push_str(&notes[..at]);
    if at == notes.len() && !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(&block);
    out.push_str(&notes[at..]);
    let parsed = wt_core::releases::parse(&out).map_err(|problem| {
        anyhow::anyhow!("{NOTES} with the v{} entry: {problem}", entry.version)
    })?;
    if parsed.first() != Some(entry) {
        bail!("{NOTES} would not list v{} first", entry.version);
    }
    Ok(out)
}

/// The GitHub release body: the highlights, then how the build is verified.
fn release_body(entry: &wt_core::releases::Release, sha: &str) -> String {
    let mut body = String::new();
    for highlight in &entry.highlights {
        body.push_str(&format!("- {highlight}\n"));
    }
    body.push_str(&format!(
        "\n---\nNative wt for Apple silicon macOS, built from `{sha}`.\n\nDownloads are verified against `wt-release.json` and `SHA256SUMS`.\n"
    ));
    body
}

/// What the release refuses on, read before anything is changed.
#[derive(Debug, Clone)]
struct Facts {
    host: &'static str,
    release_targets: Vec<String>,
    branch: String,
    clean: bool,
    contains_origin_main: bool,
    head: String,
    head_stamped: bool,
    current: Version,
    tag_local: bool,
    tag_remote: bool,
    release_exists: bool,
    /// The account gh acts as, or why it cannot release to this repository.
    gh: Result<String, String>,
}

fn refusals(facts: &Facts, version: Version) -> Vec<String> {
    let tag = format!("v{version}");
    let mut refusals = Vec::new();
    if facts.release_targets != [facts.host] {
        refusals.push(format!(
            "a release publishes {} (scripts/package-native.py RELEASE_TARGETS), and this machine builds only {}",
            facts.release_targets.join(", "),
            facts.host
        ));
    }
    if facts.branch != "main" {
        refusals.push(format!(
            "releases are cut from main, and this checkout is on {}",
            if facts.branch.is_empty() {
                "a detached HEAD"
            } else {
                &facts.branch
            }
        ));
    }
    if !facts.clean {
        refusals.push("the tree has uncommitted changes".into());
    }
    if !facts.contains_origin_main {
        refusals.push("HEAD does not contain origin/main; pull first".into());
    }
    if !facts.head_stamped {
        refusals.push(format!(
            "HEAD {} has not passed cargo xtask preflight; run it first",
            short(&facts.head)
        ));
    }
    if version <= facts.current {
        refusals.push(format!(
            "{tag} is not newer than the current v{}",
            facts.current
        ));
    }
    if facts.tag_local {
        refusals.push(format!("tag {tag} already exists here"));
    }
    if facts.tag_remote {
        refusals.push(format!("tag {tag} already exists on origin"));
    }
    if facts.release_exists {
        refusals.push(format!("GitHub already has a release {tag}"));
    }
    if let Err(problem) = &facts.gh {
        refusals.push(problem.clone());
    }
    refusals
}

fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        _ => "an unsupported platform",
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn run(root: &Path, program: &str, args: &[&str]) -> Result<Output> {
    Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("starting {program}"))
}

/// Stdout of a command that must succeed.
fn text(root: &Path, program: &str, args: &[&str]) -> Result<String> {
    let output = run(root, program, args)?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn succeeds(root: &Path, program: &str, args: &[&str]) -> Result<bool> {
    Ok(run(root, program, args)?.status.success())
}

fn python() -> String {
    std::env::var("PYTHON").unwrap_or_else(|_| "python3".into())
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

/// `owner/name` of a GitHub remote URL in any of its usual forms.
fn github_slug(url: &str) -> Option<String> {
    let path = url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit_once("github.com")?
        .1
        .trim_start_matches([':', '/']);
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .then(|| format!("{owner}/{name}"))
}

fn gh_account(root: &Path, slug: &str) -> Result<String, String> {
    let view = run(
        root,
        "gh",
        &[
            "repo",
            "view",
            slug,
            "--json",
            "viewerPermission",
            "--jq",
            ".viewerPermission",
        ],
    )
    .map_err(|error| format!("gh is not available: {error:#}"))?;
    let permission = String::from_utf8_lossy(&view.stdout).trim().to_owned();
    if !view.status.success() {
        return Err(format!(
            "gh cannot read {slug} (log in with gh auth login, or switch to the account that can): {}",
            String::from_utf8_lossy(&view.stderr).trim()
        ));
    }
    if !matches!(permission.as_str(), "ADMIN" | "MAINTAIN" | "WRITE") {
        return Err(format!(
            "gh's account has {permission} access to {slug}; releasing needs write access"
        ));
    }
    text(root, "gh", &["api", "user", "--jq", ".login"]).map_err(|error| format!("{error:#}"))
}

fn current_version(root: &Path) -> Result<Version> {
    let manifest: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("Cargo.toml")).context("reading Cargo.toml")?,
    )
    .context("parsing Cargo.toml")?;
    manifest["workspace"]["package"]["version"]
        .as_str()
        .and_then(Version::parse)
        .context("Cargo.toml has no [workspace.package] version X.Y.Z")
}

fn gather(root: &Path, version: Version) -> Result<(Facts, String)> {
    let tag = format!("v{version}");
    // An SSH host alias (`git@github-work:owner/repo`) names no GitHub host
    // in the URL; gh resolves it through the SSH configuration.
    let slug = match github_slug(&text(root, "git", &["remote", "get-url", "origin"])?) {
        Some(slug) => slug,
        None => text(
            root,
            "gh",
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "--jq",
                ".nameWithOwner",
            ],
        )
        .ok()
        .filter(|slug| slug.contains('/'))
        .context("origin is not a GitHub repository")?,
    };
    text(root, "git", &["fetch", "--quiet", "origin", "main"])?;
    let targets = text(root, &python(), &["scripts/package-native.py", "targets"])?;
    let facts = Facts {
        host: host_target(),
        release_targets: targets.lines().map(str::to_owned).collect(),
        branch: run(root, "git", &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())?,
        clean: text(
            root,
            "git",
            &["status", "--porcelain", "--untracked-files=no"],
        )?
        .is_empty(),
        contains_origin_main: succeeds(
            root,
            "git",
            &["merge-base", "--is-ancestor", "origin/main", "HEAD"],
        )?,
        head: text(root, "git", &["rev-parse", "HEAD"])?,
        head_stamped: succeeds(root, "bash", &["scripts/preflight-stamped.sh", "HEAD"])?,
        current: current_version(root)?,
        tag_local: succeeds(
            root,
            "git",
            &[
                "rev-parse",
                "--quiet",
                "--verify",
                &format!("refs/tags/{tag}"),
            ],
        )?,
        tag_remote: !text(
            root,
            "git",
            &["ls-remote", "--tags", "origin", &format!("refs/tags/{tag}")],
        )?
        .is_empty(),
        release_exists: succeeds(
            root,
            "gh",
            &[
                "release", "view", &tag, "--repo", &slug, "--json", "tagName",
            ],
        )
        .unwrap_or(false),
        gh: gh_account(root, &slug),
    };
    Ok((facts, slug))
}

/// The manifest with `[workspace.package] version` set to `next`; nothing else changes.
fn bump_manifest(manifest: &str, current: Version, next: Version) -> Result<String> {
    let from = format!("version = \"{current}\"");
    let mut section = "";
    let mut replaced = 0;
    let mut out = String::with_capacity(manifest.len());
    for line in manifest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed;
        }
        if section == "[workspace.package]" && trimmed == from {
            out.push_str(&line.replacen(&from, &format!("version = \"{next}\""), 1));
            replaced += 1;
        } else {
            out.push_str(line);
        }
    }
    if replaced != 1 {
        bail!("Cargo.toml has no single [workspace.package] {from} line to bump");
    }
    Ok(out)
}

fn commit_message(entry: &wt_core::releases::Release) -> String {
    let mut message = format!("Release v{}: {}\n", entry.version, entry.title);
    if !entry.highlights.is_empty() {
        message.push('\n');
    }
    for highlight in &entry.highlights {
        message.push_str(&format!("- {highlight}\n"));
    }
    message
}

/// Puts Cargo.toml, Cargo.lock and the notes back as they were unless the
/// release commit has replaced them.
struct Restore {
    root: PathBuf,
    files: Vec<(&'static str, Vec<u8>)>,
}

impl Restore {
    fn take(root: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for name in ["Cargo.toml", "Cargo.lock", NOTES] {
            files.push((
                name,
                std::fs::read(root.join(name)).with_context(|| format!("reading {name}"))?,
            ));
        }
        Ok(Self {
            root: root.to_owned(),
            files,
        })
    }

    fn now(&mut self) {
        for (name, bytes) in self.files.drain(..) {
            if let Err(error) = std::fs::write(self.root.join(name), bytes) {
                eprintln!("release: could not restore {name}: {error}; run git checkout -- {name}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.now();
    }
}

struct Steps {
    started: Instant,
    times: Vec<(&'static str, f64)>,
    current: Option<(&'static str, Instant)>,
}

impl Steps {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            times: Vec::new(),
            current: None,
        }
    }

    fn step(&mut self, name: &'static str, line: impl fmt::Display) {
        self.finish();
        println!("release: {line}");
        self.current = Some((name, Instant::now()));
    }

    fn finish(&mut self) {
        if let Some((name, at)) = self.current.take() {
            self.times.push((name, at.elapsed().as_secs_f64()));
        }
    }

    fn summary(&mut self) -> String {
        self.finish();
        let parts: Vec<_> = self
            .times
            .iter()
            .filter(|(_, seconds)| *seconds >= 1.0)
            .map(|(name, seconds)| format!("{name} {}", duration(*seconds)))
            .collect();
        format!(
            "{} ({})",
            duration(self.started.elapsed().as_secs_f64()),
            parts.join(", ")
        )
    }
}

fn duration(seconds: f64) -> String {
    let seconds = seconds.round() as u64;
    if seconds >= 60 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

/// Runs a step's command with its output shown, failing with the step name.
fn shown(root: &Path, step: &str, command: &mut Command) -> Result<()> {
    let status = command
        .current_dir(root)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("{step}: starting {:?}", command.get_program()))?;
    if !status.success() {
        bail!("{step} failed ({status})");
    }
    Ok(())
}

/// Runs a step's command quietly, printing its output only when it fails.
fn quiet(root: &Path, step: &str, command: &mut Command) -> Result<String> {
    let output = command
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("{step}: starting {:?}", command.get_program()))?;
    if !output.status.success() {
        eprint!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        bail!("{step} failed ({})", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn run_release(root: &Path, options: &Options) -> Result<()> {
    let root = &root
        .canonicalize()
        .context("resolving the repository root")?;
    let version = options.version;
    let tag = format!("v{version}");
    let entry = notes_entry(options, &text(root, "date", &["+%Y-%m-%d"])?)?;
    let mut steps = Steps::new();
    steps.step("checks", format!("checking that {tag} can be released"));
    let (facts, slug) = gather(root, version)?;
    let refused = refusals(&facts, version);
    if !refused.is_empty() {
        bail!("refusing to release {tag}:\n  - {}", refused.join("\n  - "));
    }
    let account = facts.gh.clone().unwrap_or_default();
    let parent = facts.head.clone();

    steps.step(
        "bump",
        format!("bumping wt-app v{} -> {tag}", facts.current),
    );
    let mut restore = Restore::take(root)?;
    let manifest =
        String::from_utf8(restore.files[0].1.clone()).context("Cargo.toml is not UTF-8")?;
    std::fs::write(
        root.join("Cargo.toml"),
        bump_manifest(&manifest, facts.current, version)?,
    )
    .context("writing Cargo.toml")?;
    let notes = String::from_utf8(restore.files[2].1.clone())
        .with_context(|| format!("{NOTES} is not UTF-8"))?;
    std::fs::write(root.join(NOTES), with_entry(&notes, &entry)?)
        .with_context(|| format!("writing {NOTES}"))?;
    quiet(
        root,
        "cargo update",
        Command::new(cargo()).args(["update", "--workspace", "--offline", "--quiet"]),
    )?;
    quiet(
        root,
        "cargo metadata --locked",
        Command::new(cargo()).args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ]),
    )?;

    steps.step(
        "commit",
        format!(
            "committing \"{}\"",
            commit_message(&entry).lines().next().unwrap_or_default()
        ),
    );
    let sha = commit(root, &parent, &entry, options.dry_run)?;
    if !succeeds(root, "bash", &["scripts/preflight-stamped.sh", &sha])? {
        bail!(
            "the release commit {} changes more than the version and its notes entry, so it would not inherit {}'s preflight stamp",
            short(&sha),
            short(&parent)
        );
    }

    steps.step(
        "build",
        format!(
            "building wt-app and wt-launcher for {} as {}",
            facts.host,
            short(&sha)
        ),
    );
    // SOURCE_DATE_EPOCH reaches only the packaging step. The `cc` crate reruns
    // the ring and libsqlite3-sys build scripts when it changes, and it differs
    // per commit, so here it would rebuild both and every crate above them.
    shown(
        root,
        "release build",
        Command::new(cargo())
            .args([
                "build",
                "-p",
                "wt-app",
                "-p",
                "wt-launcher",
                "--release",
                "--locked",
            ])
            .env("WT_BUILD_ID", &sha)
            .env_remove("SOURCE_DATE_EPOCH"),
    )?;

    let dist = root.join("target/wt-release").join(if options.dry_run {
        format!("{tag}-dry-run")
    } else {
        tag.clone()
    });
    steps.step(
        "package",
        format!("packaging and verifying into {}", dist.display()),
    );
    package(root, &dist, &tag, &sha, facts.host)?;

    steps.step(
        "exercise",
        "exercising install, update, rollback and launcher recovery on the optimized build",
    );
    quiet(
        root,
        "release exercise",
        Command::new(python()).args([
            "scripts/native-release-check.py",
            "--binary",
            "target/release/wt",
            "--launcher",
            "target/release/wt-launcher",
        ]),
    )?;

    if options.dry_run {
        restore.now();
        println!(
            "release: dry run passed in {}; {tag} would be {} on main, released by {account}; assets in {}",
            steps.summary(),
            short(&sha),
            dist.display()
        );
        return Ok(());
    }
    publish(root, &mut steps, &mut restore, &slug, &entry, &sha, &dist)?;
    println!(
        "release: {tag} pushed and drafted in {}; the Native release run publishes it: https://github.com/{slug}/actions/workflows/release.yml",
        steps.summary()
    );
    Ok(())
}

/// The release commit, made from a scratch index so neither HEAD nor the
/// index moves until the push succeeds.
fn commit(
    root: &Path,
    parent: &str,
    entry: &wt_core::releases::Release,
    dry_run: bool,
) -> Result<String> {
    let index = tempfile_path(root, "release-index")?;
    let git = |args: &[&str]| -> Result<String> {
        quiet(
            root,
            "commit",
            Command::new("git").args(args).env("GIT_INDEX_FILE", &index),
        )
    };
    git(&["read-tree", parent])?;
    git(&["update-index", "--", "Cargo.toml", "Cargo.lock", NOTES])?;
    let tree = git(&["write-tree"])?;
    let message = commit_message(entry);
    let mut args = vec![
        "commit-tree",
        tree.as_str(),
        "-p",
        parent,
        "-m",
        message.trim_end(),
    ];
    // A dry run's commit is never pushed; signing it would only prompt.
    if dry_run {
        args.push("--no-gpg-sign");
    }
    let sha = git(&args);
    let _ = std::fs::remove_file(&index);
    sha
}

fn tempfile_path(root: &Path, name: &str) -> Result<PathBuf> {
    let dir = root.join("target/wt-release");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    Ok(path)
}

fn package(root: &Path, dist: &Path, tag: &str, sha: &str, target: &str) -> Result<()> {
    if dist.exists() {
        std::fs::remove_dir_all(dist).with_context(|| format!("clearing {}", dist.display()))?;
    }
    let epoch = text(root, "git", &["show", "-s", "--format=%ct", sha])?;
    let dist_arg = dist
        .to_str()
        .context("the target directory path is not UTF-8")?;
    quiet(
        root,
        "package",
        Command::new(python())
            .args([
                "scripts/package-native.py",
                "package",
                "--release",
                tag,
                "--build-id",
                sha,
                "--target",
                target,
                "--bin-dir",
                "target/release",
                "--output",
                dist_arg,
            ])
            .env("SOURCE_DATE_EPOCH", epoch),
    )?;
    quiet(
        root,
        "manifest",
        Command::new(python()).args([
            "scripts/package-native.py",
            "manifest",
            "--release",
            tag,
            "--build-id",
            sha,
            "--output",
            dist_arg,
            "--installer",
            "scripts/install.sh",
        ]),
    )?;
    for entry in std::fs::read_dir(dist)? {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".artifact.json") {
            std::fs::remove_file(&path)?;
        }
    }
    // The check the Native release run makes on the uploaded draft.
    quiet(
        root,
        "verify",
        Command::new(python()).args([
            "scripts/package-native.py",
            "verify",
            "--release",
            tag,
            "--build-id",
            sha,
            "--dir",
            dist_arg,
            "--installer",
            "scripts/install.sh",
        ]),
    )?;
    Ok(())
}

/// `text` as one POSIX shell word, for a command printed for a person to run.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn assets(dist: &Path) -> Result<Vec<String>> {
    let mut assets = Vec::new();
    for entry in std::fs::read_dir(dist)? {
        assets.push(entry?.path().to_string_lossy().into_owned());
    }
    assets.sort();
    Ok(assets)
}

fn publish(
    root: &Path,
    steps: &mut Steps,
    restore: &mut Restore,
    slug: &str,
    entry: &wt_core::releases::Release,
    sha: &str,
    dist: &Path,
) -> Result<()> {
    let tag = &format!("v{}", entry.version);
    let title = format!("wt {tag}: {}", entry.title);
    let notes = tempfile_path(root, &format!("{tag}-notes.md"))?;
    std::fs::write(&notes, release_body(entry, sha))
        .with_context(|| format!("writing {}", notes.display()))?;
    let notes = notes
        .to_str()
        .context("the target directory path is not UTF-8")?;
    let retry = format!(
        "gh release create {tag} --draft --verify-tag --target {sha} --title {} --notes-file {notes}",
        shell_quote(&title)
    );
    steps.step("tag", format!("tagging {} as {tag}", short(sha)));
    quiet(
        root,
        "tag",
        Command::new("git").args([
            "tag",
            "--annotate",
            tag,
            "--message",
            &format!("wt {tag}"),
            sha,
        ]),
    )?;

    steps.step("push", format!("pushing main and {tag} to origin together"));
    let pushed = Command::new("git")
        .args([
            "push",
            "--atomic",
            "origin",
            &format!("{sha}:refs/heads/main"),
            &format!("refs/tags/{tag}:refs/tags/{tag}"),
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .status()
        .context("starting git push")?;
    if !pushed.success() {
        let remote = text(
            root,
            "git",
            &["ls-remote", "origin", &format!("refs/tags/{tag}")],
        )
        .unwrap_or_default();
        if remote.is_empty() {
            let _ = quiet(
                root,
                "untag",
                Command::new("git").args(["tag", "--delete", tag]),
            );
            bail!(
                "push failed ({pushed}); nothing was published, the local {tag} tag is deleted and Cargo.toml and Cargo.lock are restored"
            );
        }
        bail!(
            "push reported {pushed}, but origin has {tag}: never delete or move it. Check origin's main, then run: git pull --ff-only, and finish with: {retry} {}; gh workflow run release.yml --ref {tag}",
            assets(dist)?.join(" ")
        );
    }
    // main gets the commit it already pushed; the working tree goes back to
    // HEAD first so the fast-forward finds it clean.
    restore.now();
    quiet(
        root,
        "fast-forward main",
        Command::new("git").args(["merge", "--ff-only", "--quiet", sha]),
    )?;

    steps.step("draft", format!("uploading the {tag} draft release"));
    let files = assets(dist)?;
    let mut create = vec![
        "release",
        "create",
        tag,
        "--repo",
        slug,
        "--draft",
        "--verify-tag",
        "--target",
        sha,
        "--title",
        &title,
        "--notes-file",
        notes,
    ];
    create.extend(files.iter().map(String::as_str));
    if let Err(error) = quiet(root, "draft", Command::new("gh").args(&create)) {
        let left = succeeds(
            root,
            "gh",
            &["release", "view", tag, "--repo", slug, "--json", "isDraft"],
        )?;
        if left {
            let _ = quiet(
                root,
                "delete draft",
                Command::new("gh").args(["release", "delete", tag, "--repo", slug, "--yes"]),
            );
        }
        bail!(
            "{error:#}. main and {tag} are pushed (never delete or move the tag){}; retry with: {retry} {}; then: gh workflow run release.yml --ref {tag}",
            if left {
                " and the partial draft is deleted"
            } else {
                ""
            },
            files.join(" ")
        );
    }

    steps.step(
        "dispatch",
        format!("starting the Native release run on {tag}"),
    );
    if let Err(error) = quiet(
        root,
        "dispatch",
        Command::new("gh").args([
            "workflow",
            "run",
            "release.yml",
            "--repo",
            slug,
            "--ref",
            tag,
        ]),
    ) {
        bail!(
            "{error:#}. {tag} is drafted; start its publication with: gh workflow run release.yml --ref {tag}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn ready() -> Facts {
        Facts {
            host: "aarch64-apple-darwin",
            release_targets: vec!["aarch64-apple-darwin".into()],
            branch: "main".into(),
            clean: true,
            contains_origin_main: true,
            head: "a".repeat(40),
            head_stamped: true,
            current: Version(0, 2, 18),
            tag_local: false,
            tag_remote: false,
            release_exists: false,
            gh: Ok("micthiesen".into()),
        }
    }

    #[test]
    fn arguments_take_a_version_a_subject_highlights_and_dry_run() {
        assert_eq!(
            parse(&args(&[
                "v0.2.19",
                "--subject",
                "Faster releases",
                "--highlight",
                "One",
                "--highlight",
                " Two ",
                "--dry-run"
            ]))
            .unwrap(),
            Options {
                version: Version(0, 2, 19),
                subject: "Faster releases".into(),
                highlights: vec!["One".into(), "Two".into()],
                dry_run: true
            }
        );
        assert_eq!(
            parse(&args(&["0.3.0", "--subject", "A"])).unwrap().version,
            Version(0, 3, 0)
        );
        for bad in [
            &[][..],
            &["0.3.0"],
            &["0.3.0", "--subject", "A", "--highlight"],
            &["0.2"],
            &["0.2.19.1"],
            &["v0.2.x"],
            &["0.2.19", "0.2.20"],
            &["0.2.19", "--subject"],
            &["0.2.19", "--force"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn a_ready_checkout_is_not_refused() {
        assert_eq!(refusals(&ready(), Version(0, 2, 19)), Vec::<String>::new());
    }

    #[test]
    fn each_unmet_condition_is_named() {
        type Unmet = fn(&mut Facts);
        let cases: Vec<(Unmet, &str)> = vec![
            (
                |f| f.host = "x86_64-apple-darwin",
                "this machine builds only x86_64-apple-darwin",
            ),
            (
                |f| f.release_targets.push("x86_64-unknown-linux-gnu".into()),
                "a release publishes aarch64-apple-darwin, x86_64-unknown-linux-gnu",
            ),
            (|f| f.branch = "topic".into(), "this checkout is on topic"),
            (|f| f.branch = String::new(), "on a detached HEAD"),
            (|f| f.clean = false, "uncommitted changes"),
            (
                |f| f.contains_origin_main = false,
                "does not contain origin/main",
            ),
            (
                |f| f.head_stamped = false,
                "has not passed cargo xtask preflight",
            ),
            (
                |f| f.current = Version(0, 2, 19),
                "v0.2.19 is not newer than the current v0.2.19",
            ),
            (|f| f.tag_local = true, "tag v0.2.19 already exists here"),
            (
                |f| f.tag_remote = true,
                "tag v0.2.19 already exists on origin",
            ),
            (|f| f.release_exists = true, "already has a release v0.2.19"),
            (
                |f| f.gh = Err("gh cannot read micthiesen/wt".into()),
                "gh cannot read",
            ),
        ];
        for (unmet, expected) in cases {
            let mut facts = ready();
            unmet(&mut facts);
            let refused = refusals(&facts, Version(0, 2, 19));
            assert_eq!(refused.len(), 1, "{expected}: {refused:?}");
            assert!(refused[0].contains(expected), "{expected}: {refused:?}");
        }
    }

    #[test]
    fn the_bump_changes_only_the_workspace_version() {
        let manifest = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.2.18\"\nedition = \"2024\"\n\n[workspace.dependencies]\nfoo = { version = \"0.2.18\" }\n\n[other]\nversion = \"0.2.18\"\n";
        let bumped = bump_manifest(manifest, Version(0, 2, 18), Version(0, 2, 19)).unwrap();
        assert_eq!(
            bumped,
            manifest.replacen(
                "version = \"0.2.18\"\nedition",
                "version = \"0.2.19\"\nedition",
                1
            )
        );
        assert!(bump_manifest(manifest, Version(0, 2, 17), Version(0, 2, 19)).is_err());
    }

    #[test]
    fn origin_urls_name_their_repository() {
        for url in [
            "git@github.com:micthiesen/wt.git",
            "https://github.com/micthiesen/wt",
            "https://github.com/micthiesen/wt.git\n",
            "ssh://git@github.com/micthiesen/wt.git",
        ] {
            assert_eq!(github_slug(url).as_deref(), Some("micthiesen/wt"), "{url}");
        }
        assert_eq!(github_slug("/Users/me/wt"), None);
    }

    fn options(subject: &str, highlights: &[&str]) -> Options {
        Options {
            version: Version(0, 2, 38),
            subject: subject.into(),
            highlights: highlights.iter().map(|text| (*text).to_owned()).collect(),
            dry_run: false,
        }
    }

    #[test]
    fn notes_that_would_not_read_well_are_refused_before_anything_changes() {
        let entry = notes_entry(&options("What's new", &["One", "Two"]), "2026-12-12").unwrap();
        assert_eq!(entry.highlights, ["One", "Two"]);
        for (subject, highlights, problem) in [
            ("What's new", &[][..], "no highlights"),
            ("What's new", &["1", "2", "3", "4", "5"], "at most 4"),
            (&*"x".repeat(80), &["One"], "72"),
            ("What's new", &[&*"x".repeat(90)], "80"),
            ("What's new", &["- a list item"], "Markdown"),
            ("Old \u{2014} new", &["One"], "em dash"),
        ] {
            let error = notes_entry(&options(subject, highlights), "2026-12-12")
                .unwrap_err()
                .to_string();
            assert!(error.contains(problem), "{problem}: {error}");
        }
    }

    #[test]
    fn the_entry_goes_above_the_newest_release_and_the_file_still_parses() {
        let notes = "# Notes, newest first.\n\n[[release]]\nversion = \"0.2.37\"\ndate = \"2026-12-11\"\ntitle = \"Older\"\n";
        let entry = notes_entry(
            &options("Say \"hi\" \\ back", &["One", "Two"]),
            "2026-12-12",
        )
        .unwrap();
        let written = with_entry(notes, &entry).unwrap();
        assert!(written.starts_with("# Notes, newest first.\n\n[[release]]\nversion = \"0.2.38\""));
        let parsed = wt_core::releases::parse(&written).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], entry);
        assert!(
            with_entry(&written, &entry).is_err(),
            "a version is listed once"
        );
        let mut older = entry.clone();
        older.version = wt_core::releases::Version(0, 2, 30);
        assert!(with_entry(notes, &older).is_err(), "newest first");
        assert_eq!(
            wt_core::releases::parse(&with_entry("", &entry).unwrap()).unwrap(),
            [entry]
        );
    }

    #[test]
    fn the_commit_and_the_github_release_carry_the_notes() {
        let entry = notes_entry(&options("Local releases", &["One", "Two"]), "2026-12-12").unwrap();
        assert_eq!(
            commit_message(&entry),
            "Release v0.2.38: Local releases\n\n- One\n- Two\n"
        );
        let body = release_body(&entry, "abc123");
        assert!(body.starts_with("- One\n- Two\n\n---\n"), "{body}");
        assert!(body.contains("built from `abc123`"), "{body}");
        assert_eq!(shell_quote("wt v1: it's"), "'wt v1: it'\\''s'");
    }

    /// The rule the pre-push hook and the release command share: a stamped
    /// commit, or a version-only bump on top of one.
    #[test]
    fn a_version_only_bump_inherits_the_preflight_stamp() {
        let script = crate::repo_root().join("scripts/preflight-stamped.sh");
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                ])
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let commit = |files: &[(&str, &str)], message: &str| {
            for (name, body) in files {
                std::fs::write(repo.path().join(name), body).unwrap();
            }
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", message]);
            git(&["rev-parse", "HEAD"])
        };
        let stamped = |sha: &str| {
            Command::new("bash")
                .arg(&script)
                .arg(sha)
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        };
        git(&["init", "-q", "-b", "main"]);
        let manifest = "[workspace.package]\nversion = \"0.1.0\"\n";
        let lock = "[[package]]\nname = \"wt-app\"\nversion = \"0.1.0\"\n";
        let notes = "# Notes\n\n[[release]]\nversion = \"0.1.0\"\n";
        let base = commit(
            &[
                ("Cargo.toml", manifest),
                ("Cargo.lock", lock),
                ("releases.toml", notes),
                ("lib.rs", "a"),
            ],
            "base",
        );
        assert!(!stamped(&base));
        let stamps = repo.path().join(".git/wt-preflight");
        std::fs::create_dir_all(&stamps).unwrap();
        std::fs::write(stamps.join(&base), "").unwrap();
        assert!(stamped(&base));
        let bump = commit(
            &[
                ("Cargo.toml", &manifest.replace("0.1.0", "0.1.1")),
                ("Cargo.lock", &lock.replace("0.1.0", "0.1.1")),
                (
                    "releases.toml",
                    &notes.replace("\n\n", "\n\n[[release]]\nversion = \"0.1.1\"\n\n"),
                ),
            ],
            "Release v0.1.1",
        );
        assert!(
            stamped(&bump),
            "a version bump with its notes entry inherits"
        );
        let code = commit(&[("lib.rs", "b")], "code");
        assert!(!stamped(&code), "a code change needs its own run");
        git(&["reset", "-q", "--hard", &base]);
        let rewrite = commit(&[("releases.toml", "# Notes\n")], "rewrite notes");
        assert!(
            !stamped(&rewrite),
            "a notes change that removes lines needs its own run"
        );
        git(&["reset", "-q", "--hard", &base]);
        let dependency = commit(
            &[(
                "Cargo.toml",
                &format!("{manifest}[dependencies]\nfoo = \"1\"\n"),
            )],
            "dependency",
        );
        assert!(
            !stamped(&dependency),
            "a manifest change beyond the version needs its own run"
        );
    }
}
