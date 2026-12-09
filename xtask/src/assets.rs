use crate::command;
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

#[derive(Args)]
pub struct Options {
    #[arg(long)]
    pub source: Option<PathBuf>,
    #[arg(long)]
    pub output: Option<PathBuf>,
    #[arg(long)]
    pub skip_frontend: bool,
}

pub fn prepare(root: &Path, options: &Options, stopping: &AtomicBool) -> Result<()> {
    fs::create_dir_all(root.join(".run"))?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".run/pasion-build.lock"))?;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                ensure!(
                    !stopping.load(std::sync::atomic::Ordering::Relaxed),
                    "Pasion build interrupted"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let source = match &options.source {
        Some(path) => path.canonicalize()?,
        None => pinned_source(root, stopping)?,
    };
    let output = std::path::absolute(
        options
            .output
            .clone()
            .unwrap_or_else(|| root.join("resources/pasion")),
    )?;
    fs::create_dir_all(&output)?;
    for (name, relative) in [
        ("templates", "templates"),
        ("translations", "translations"),
        ("cedar", "policies/cedar"),
    ] {
        copy_tree(&source.join(relative), &output.join(name))?;
    }
    // Keep embedding-specific branding here; never mutate the pinned upstream.
    let shell = output.join("templates/app.html");
    let html = fs::read_to_string(&shell)?;
    ensure!(
        html.contains("</head>") && html.contains("<body>"),
        "Pasion app template is missing the expected head or body"
    );
    let head = include_str!("../../crates/frontend/branding/pasion-head.html");
    let header = include_str!("../../crates/frontend/branding/pasion-header.html");
    fs::write(
        shell,
        html.replacen("</head>", &format!("{head}\n  </head>"), 1)
            .replacen(
                "<body>",
                &format!("<body class=\"hagency-auth\">\n{header}"),
                1,
            ),
    )?;
    if !options.skip_frontend {
        let frontend_source = prepare_frontend_source(root, &source, stopping)?;
        let dx = dioxus_cli(root, stopping)?;
        command::checked(
            Command::new(dx)
                .current_dir(&frontend_source)
                .env("CARGO_TARGET_DIR", source.join("target"))
                .args([
                    "build",
                    "--release",
                    "--package",
                    "pasion-frontend",
                    "--base-path",
                    "/auth/",
                    "--debug-symbols",
                    "false",
                    "--locked",
                ]),
            stopping,
        )?;
        copy_tree(
            &source.join("target/dx/pasion-frontend/release/web/public"),
            &output.join("public"),
        )?;
        retain_current_frontend_entrypoint(&output.join("public"))?;
    }
    fs::write(output.join("SOURCE"), format!("{}\n", source.display()))?;
    println!("Prepared Pasion resources: {}", output.display());
    Ok(())
}

/// Apply embedding fixes in an owned build copy, preserving the selected source
/// checkout (including a caller-supplied --source) and Cargo's pinned git cache.
fn prepare_frontend_source(root: &Path, source: &Path, stopping: &AtomicBool) -> Result<PathBuf> {
    let destination = root.join(".run/pasion-frontend-source");
    let marker = destination.join(".hagency-build-copy");
    ensure!(
        source != destination,
        "Pasion source must differ from the generated frontend build copy"
    );
    if destination.exists() {
        ensure!(
            marker.is_file(),
            "Refusing to replace an unowned Pasion frontend directory"
        );
        fs::remove_dir_all(&destination)?;
    }
    fs::create_dir_all(&destination)?;
    fs::write(&marker, "Hagency generated frontend build copy\n")?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if [".git", "target", ".run"]
            .iter()
            .any(|name| entry.file_name() == *name)
        {
            continue;
        }
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    let patch = root.join("xtask/patches/pasion-registration-availability.patch");
    command::checked(
        Command::new("git")
            .current_dir(&destination)
            .arg("apply")
            .arg("--check")
            .arg(&patch),
        stopping,
    )?;
    command::checked(
        Command::new("git")
            .current_dir(&destination)
            .arg("apply")
            .arg(&patch),
        stopping,
    )?;
    Ok(destination)
}

/// Embedded Pasion discovers its entry point by scanning assets rather than
/// reading index.html. Dioxus retains old hashed bundles between builds.
fn retain_current_frontend_entrypoint(public: &Path) -> Result<()> {
    let index = fs::read_to_string(public.join("index.html"))?;
    let script = index
        .split("<script")
        .skip(1)
        .find_map(|tag| {
            let src = tag.split("src=\"").nth(1)?.split('"').next()?;
            let name = src.rsplit('/').next()?;
            (name.starts_with("pasion-frontend-") && name.ends_with(".js")).then_some(name)
        })
        .context("Pasion index.html has no hashed frontend entry point")?;
    ensure!(
        public.join("assets").join(script).is_file(),
        "Pasion entry point is missing"
    );
    for entry in fs::read_dir(public.join("assets"))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("pasion-frontend-") && name.ends_with(".js") && name != script {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The git repository Cargo.toml takes Pasion from.
pub fn pasion_repository(root: &Path) -> Result<String> {
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    manifest["workspace"]["dependencies"]["pasion-backend"]
        .get("git")
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .context("Pasion dependency needs a git repository")
}

fn pinned_source(root: &Path, stopping: &AtomicBool) -> Result<PathBuf> {
    let manifest: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    let dependency = &manifest["workspace"]["dependencies"]["pasion-backend"];
    if let Some(path) = dependency.get("path").and_then(toml::Value::as_str) {
        let path = root.join(path).canonicalize()?;
        return Ok(path
            .parent()
            .and_then(Path::parent)
            .context("Pasion backend path needs a workspace parent")?
            .into());
    }
    let repository = dependency
        .get("git")
        .and_then(toml::Value::as_str)
        .context("Pasion dependency needs a git repository")?;
    let revision = locked_pasion_revision(root, repository)?;
    let source = root.join(".run/pasion-source");
    fs::create_dir_all(&source)?;
    if !source.join(".git").exists() {
        command::checked(
            Command::new("git").arg("-C").arg(&source).arg("init"),
            stopping,
        )?;
        command::checked(
            Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(["remote", "add", "origin", repository]),
            stopping,
        )?;
    }
    command::checked(
        Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["fetch", "--depth", "1", "origin", &revision]),
        stopping,
    )?;
    command::checked(
        Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["checkout", "--detach", &revision]),
        stopping,
    )?;
    // A pinned HEAD alone does not prove the cached sources are unchanged.
    command::checked(
        Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["diff", "--quiet", "HEAD", "--"]),
        stopping,
    )?;
    Ok(source)
}

fn locked_pasion_revision(root: &Path, repository: &str) -> Result<String> {
    let lock: toml::Value = toml::from_str(&fs::read_to_string(root.join("Cargo.lock"))?)?;
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .context("Cargo.lock has no packages")?;
    let mut matches = packages.iter().filter(|package| {
        package.get("name").and_then(toml::Value::as_str) == Some("pasion-backend")
    });
    let package = matches.next().context("Cargo.lock has no Pasion backend")?;
    ensure!(
        matches.next().is_none(),
        "Cargo.lock has multiple Pasion backends"
    );
    let source = package
        .get("source")
        .and_then(toml::Value::as_str)
        .context("Locked Pasion backend needs a git source")?;
    let (git_source, revision) = source
        .rsplit_once('#')
        .context("Locked Pasion source needs a commit")?;
    let expected = format!("git+{repository}");
    ensure!(
        git_source == expected || git_source.starts_with(&format!("{expected}?")),
        "Locked Pasion repository differs from Cargo.toml"
    );
    ensure!(
        revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Locked Pasion source needs a full commit hash"
    );
    Ok(revision.into())
}

pub(crate) fn dioxus_cli(root: &Path, stopping: &AtomicBool) -> Result<PathBuf> {
    if let Ok(output) = Command::new("dx").arg("--version").output()
        && output.status.success()
        && String::from_utf8_lossy(&output.stdout).starts_with("dioxus 0.7.5 ")
    {
        return Ok("dx".into());
    }
    let cached = root.join(".run/tools/dioxus-0.7.5/dx");
    if cached.exists() {
        return Ok(cached);
    }
    let target = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-gnu",
        _ => bail!("Install dx 0.7.5 on this platform before building Pasion."),
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        "x86_64" => "x86_64",
        _ => bail!("Install dx 0.7.5 for this architecture before building Pasion."),
    };
    println!("Fetching matching Dioxus CLI 0.7.5…");
    fs::create_dir_all(cached.parent().unwrap())?;
    let download = tempfile::tempdir_in(cached.parent().unwrap())?;
    let archive = download.path().join("dx.tar.gz");
    let checksum = download.path().join("dx.sha256");
    let base =
        format!("https://github.com/DioxusLabs/dioxus/releases/download/v0.7.5/dx-{arch}-{target}");
    for (suffix, destination) in [(".tar.gz", &archive), (".sha256", &checksum)] {
        command::checked(
            Command::new("curl")
                .args([
                    "--fail",
                    "--location",
                    "--silent",
                    "--show-error",
                    "--max-time",
                    "120",
                    "--output",
                ])
                .arg(destination)
                .arg(format!("{base}{suffix}")),
            stopping,
        )?;
    }
    install_dx(&archive, &fs::read_to_string(checksum)?, &cached)?;
    Ok(cached)
}

fn install_dx(archive: &Path, checksum: &str, destination: &Path) -> Result<()> {
    let expected = checksum
        .split_whitespace()
        .next()
        .context("Dioxus checksum is empty")?;
    let mut source = fs::File::open(archive)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ensure!(actual == expected, "Dioxus CLI checksum did not match");
    let decoder = flate2::read::GzDecoder::new(fs::File::open(archive)?);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file()
            && entry.path()?.file_name().is_some_and(|name| name == "dx")
        {
            // Extract only the executable into a known path; no archive-supplied paths.
            let mut binary = tempfile::NamedTempFile::new_in(destination.parent().unwrap())?;
            std::io::copy(&mut entry, &mut binary)?;
            binary.flush()?;
            binary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))?;
            binary.persist(destination)?;
            return Ok(());
        }
    }
    bail!("Dioxus archive did not contain a dx executable")
}

pub(crate) fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)
        .with_context(|| format!("Read Pasion resources in {}", source.display()))?
    {
        let entry = entry?;
        let source = entry.path();
        let destination = destination.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &destination)?;
        } else {
            fs::copy(&source, &destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn frontend_patch_preserves_source_and_cache_and_rejects_upstream_drift() {
        let root = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("page"), "old\n").unwrap();
        fs::create_dir(source.path().join("target")).unwrap();
        fs::write(source.path().join("target/cache"), "keep").unwrap();
        let patches = root.path().join("xtask/patches");
        fs::create_dir_all(&patches).unwrap();
        fs::write(
            patches.join("pasion-registration-availability.patch"),
            "--- a/page\n+++ b/page\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .unwrap();
        let stopping = AtomicBool::new(false);
        let staged = prepare_frontend_source(root.path(), source.path(), &stopping).unwrap();
        assert_eq!(
            fs::read_to_string(source.path().join("page")).unwrap(),
            "old\n"
        );
        assert_eq!(fs::read_to_string(staged.join("page")).unwrap(), "new\n");
        assert_eq!(
            fs::read_to_string(source.path().join("target/cache")).unwrap(),
            "keep"
        );
        assert!(!staged.join("target").exists());
        fs::write(source.path().join("page"), "upstream changed\n").unwrap();
        assert!(prepare_frontend_source(root.path(), source.path(), &stopping).is_err());
        assert_eq!(
            fs::read_to_string(source.path().join("page")).unwrap(),
            "upstream changed\n"
        );
    }

    #[test]
    fn frontend_copy_refuses_unowned_directory() {
        let root = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let destination = root.path().join(".run/pasion-frontend-source");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("keep"), "operator file").unwrap();
        assert!(
            prepare_frontend_source(root.path(), source.path(), &AtomicBool::new(false)).is_err()
        );
        assert_eq!(
            fs::read_to_string(destination.join("keep")).unwrap(),
            "operator file"
        );
    }

    #[test]
    fn pasion_resources_use_exact_locked_commit_for_branch_or_revision_sources() {
        let root = tempfile::tempdir().unwrap();
        let repository = "https://github.com/meldry-com/pasion.git";
        let revision = "03cd9f94c0c0593c3979de68a0b11ee443f23933";
        for selector in [
            "branch=main",
            "rev=03cd9f94c0c0593c3979de68a0b11ee443f23933",
        ] {
            fs::write(root.path().join("Cargo.lock"), format!(
                "[[package]]\nname = 'pasion-backend'\nsource = 'git+{repository}?{selector}#{revision}'\n"
            )).unwrap();
            assert_eq!(
                locked_pasion_revision(root.path(), repository).unwrap(),
                revision
            );
        }
        for source in [
            format!("git+{repository}?branch=main"),
            format!("git+{repository}?branch=main#main"),
            format!("git+https://example.test/pasion.git?branch=main#{revision}"),
        ] {
            fs::write(
                root.path().join("Cargo.lock"),
                format!("[[package]]\nname = 'pasion-backend'\nsource = '{source}'\n"),
            )
            .unwrap();
            assert!(locked_pasion_revision(root.path(), repository).is_err());
        }
    }

    #[test]
    fn pasion_resources_refuse_missing_or_ambiguous_locked_backends() {
        let root = tempfile::tempdir().unwrap();
        let repository = "https://github.com/meldry-com/pasion.git";
        let package = "[[package]]\nname = 'pasion-backend'\nsource = 'git+https://github.com/meldry-com/pasion.git?branch=main#03cd9f94c0c0593c3979de68a0b11ee443f23933'\n";
        for lock in ["version = 4\n".to_owned(), package.repeat(2)] {
            fs::write(root.path().join("Cargo.lock"), lock).unwrap();
            assert!(locked_pasion_revision(root.path(), repository).is_err());
        }
    }

    #[test]
    fn moving_pasion_branch_does_not_change_locked_resource_checkout() {
        let upstream = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(upstream.path())
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        run_git(&["init", "--initial-branch=main"]);
        fs::write(upstream.path().join("resource"), "locked resources").unwrap();
        run_git(&["add", "resource"]);
        run_git(&["commit", "-m", "locked"]);
        let locked = run_git(&["rev-parse", "HEAD"]);
        fs::write(upstream.path().join("resource"), "new branch resources").unwrap();
        run_git(&["commit", "-am", "branch moved"]);
        assert_ne!(run_git(&["rev-parse", "HEAD"]), locked);
        let repository = upstream.path().to_str().unwrap();
        fs::write(root.path().join("Cargo.toml"), format!(
            "[workspace.dependencies]\npasion-backend = {{ git = '{repository}', branch = 'main' }}\n"
        )).unwrap();
        fs::write(root.path().join("Cargo.lock"), format!(
            "[[package]]\nname = 'pasion-backend'\nsource = 'git+{repository}?branch=main#{locked}'\n"
        )).unwrap();
        // BuildKit mounts the target cache before Git initializes the checkout.
        let cache = root.path().join(".run/pasion-source/target");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("cached"), "keep").unwrap();
        let source = pinned_source(root.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            fs::read_to_string(source.join("resource")).unwrap(),
            "locked resources"
        );
        assert!(cache.join("cached").exists());
        fs::write(source.join("resource"), "uncommitted cached source").unwrap();
        assert!(pinned_source(root.path(), &AtomicBool::new(false)).is_err());
        assert_eq!(
            fs::read_to_string(source.join("resource")).unwrap(),
            "uncommitted cached source"
        );
    }

    #[test]
    fn current_pasion_bundle_replaces_stale_mount_entrypoints() {
        let root = tempfile::tempdir().unwrap();
        let assets = root.path().join("assets");
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(
            root.path().join("index.html"),
            r#"<script type="module" src="/auth/assets/pasion-frontend-new.js"></script>"#,
        )
        .unwrap();
        std::fs::write(assets.join("pasion-frontend-old.js"), "old mount").unwrap();
        std::fs::write(assets.join("pasion-frontend-new.js"), "new mount").unwrap();
        std::fs::write(assets.join("pasion-frontend_bg-old.wasm"), "existing wasm").unwrap();
        super::retain_current_frontend_entrypoint(root.path()).unwrap();
        assert!(!assets.join("pasion-frontend-old.js").exists());
        assert!(assets.join("pasion-frontend-new.js").exists());
        assert!(assets.join("pasion-frontend_bg-old.wasm").exists());
        std::fs::remove_file(assets.join("pasion-frontend-new.js")).unwrap();
        assert!(super::retain_current_frontend_entrypoint(root.path()).is_err());
    }

    use super::*;

    #[test]
    fn checks_download_before_installing_only_the_dx_executable() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("download.tar.gz");
        let destination = dir.path().join("dx");
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, text) in [("ignored.txt", "ignore"), ("release/dx", "executable")] {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, name, text.as_bytes())
                .unwrap();
        }
        let payload = builder.into_inner().unwrap().finish().unwrap();
        let checksum: String = Sha256::digest(&payload)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        fs::write(&archive, payload).unwrap();
        assert!(install_dx(&archive, "bad-checksum", &destination).is_err());
        assert!(!destination.exists());
        install_dx(
            &archive,
            &format!("{checksum}  download.tar.gz\n"),
            &destination,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "executable");
        assert_eq!(
            fs::metadata(destination).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!dir.path().join("ignored.txt").exists());
        assert!(!dir.path().join("release").exists());
    }
}
