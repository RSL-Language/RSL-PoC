//! Subcommand implementations. Each returns an `ExitCode`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{anyhow, Context, Result};

use rsl_core::{run_single_file, RunOptions};
use rsl_pkg::{
    install::{install, uninstall},
    manifest::Manifest,
    manifest_edit::add_dependency,
    pack::{pack, read_file_from_rsp, unpack},
    registry::derive_registry_from_url,
    store::Store,
    version::Version,
};

pub fn new_pkg(name: &str) -> Result<ExitCode> {
    let dir = PathBuf::from(name);
    if dir.exists() {
        anyhow::bail!("`{}` already exists", name);
    }
    std::fs::create_dir_all(&dir)?;
    write_skeleton(&dir, name)?;
    println!("created package `{}` in {}/", name, name);
    Ok(ExitCode::SUCCESS)
}

pub fn init_pkg(name_override: Option<&str>) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let name = name_override
        .map(str::to_string)
        .or_else(|| {
            cwd.file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow!("could not determine package name from working directory"))?;
    write_skeleton(&cwd, &name)?;
    println!("initialized `{}` in {}", name, cwd.display());
    Ok(ExitCode::SUCCESS)
}

fn write_skeleton(dir: &Path, name: &str) -> Result<()> {
    let manifest = dir.join("package.toml");
    if !manifest.exists() {
        std::fs::write(
            &manifest,
            format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\n\n[entry]\n# {} = \"src/cli.rsl\"\n\n[dependencies]\n",
                name, name,
            ),
        )?;
    }
    let lib = dir.join("lib.rsl");
    if !lib.exists() {
        std::fs::write(
            &lib,
            "// rsl package entry. `import .name` from other files in this\n// package, or expose your API with `pub fn / struct / let`.\n",
        )?;
    }
    Ok(())
}

pub fn run_cmd(file: Option<PathBuf>, args: Vec<String>, no_sign: bool) -> Result<ExitCode> {
    let entry = match file {
        Some(p) => p,
        None => {
            // Project mode: load the package's lib.rsl (or the file named by
            // [entry] if there's exactly one entry).
            let root = rsl_pkg::find_package_root(&std::env::current_dir()?)
                .ok_or_else(|| anyhow!("no file given and no enclosing package.toml"))?;
            let manifest = Manifest::load(&root.join("package.toml"))?;
            let entry_path = if manifest.entry.len() == 1 {
                let (_, rel) = manifest.entry.iter().next().unwrap();
                root.join(rel)
            } else {
                root.join("lib.rsl")
            };
            entry_path
        }
    };
    let opts = RunOptions { args, no_sign, ..Default::default() };
    let code = run_single_file(entry, opts)?;
    let code: u8 = code.clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}

pub fn check_cmd(path: Option<PathBuf>) -> Result<ExitCode> {
    let entry = if let Some(p) = path {
        if p.is_file() { p } else { p.join("lib.rsl") }
    } else {
        let root = rsl_pkg::find_package_root(&std::env::current_dir()?)
            .ok_or_else(|| anyhow!("no path given and no enclosing package.toml"))?;
        root.join("lib.rsl")
    };
    let opts = RunOptions { no_sign: true, check_only: true, ..Default::default() };
    let code = run_single_file(entry, opts)?;
    let code: u8 = code.clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}

pub fn pack_cmd(path: Option<PathBuf>, out: Option<PathBuf>) -> Result<ExitCode> {
    let pkg_dir = path.unwrap_or_else(|| PathBuf::from("."));
    let manifest = Manifest::load(&pkg_dir.join("package.toml"))
        .context("reading package.toml")?;
    let v = Version::parse(&manifest.package.version)
        .ok_or_else(|| anyhow!("invalid package.version `{}`", manifest.package.version))?;
    let default_out = PathBuf::from(format!("{}-{}.rsp", manifest.package.name, v));
    let out = out.unwrap_or(default_out);
    // Sign every .rsl file in place (M4 verified-header) so the in-store
    // copy passes the runtime loader's per-file check (plan §9.5).
    sign_every_rsl(&pkg_dir)?;
    // Then bind everything together with the package-level envelope.
    rsl_crypto::sign_package(&pkg_dir)
        .with_context(|| format!("signing package at {}", pkg_dir.display()))?;
    pack(&pkg_dir, &out)?;
    println!("packed → {}", out.display());
    Ok(ExitCode::SUCCESS)
}

/// Walk `root`, ensuring every `.rsl` carries a verified header. Files that
/// already have one stay untouched.
fn sign_every_rsl(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() {
                let basename = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if basename.starts_with('.') || basename == "target" {
                    continue;
                }
                stack.push(p);
                continue;
            }
            if p.extension().and_then(|s| s.to_str()) != Some("rsl") {
                continue;
            }
            let body = std::fs::read_to_string(&p)?;
            // Strip an existing header to canonicalize the body, then hash
            // + re-sign so the in-package signatures all carry the same
            // pubkey (the local compiler.key).
            let body_only = strip_existing_header(&body);
            let mut tmp_syms = rsl_syntax::Symbols::new();
            let outcome =
                rsl_syntax::parse_module(body_only, rsl_syntax::FileId(u32::MAX), &mut tmp_syms);
            let h = rsl_syntax::ast_hash(&outcome.module, &tmp_syms);
            rsl_crypto::sign_and_rewrite(&p, body_only, rsl_crypto::AstHash::from_bytes(h))?;
        }
    }
    Ok(())
}

fn strip_existing_header(body: &str) -> &str {
    if let Some(rest) = body.strip_prefix("#!rsl/") {
        if let Some(idx) = rest.find("---\n") {
            return &rest[idx + 4..];
        }
    }
    body
}

pub fn add_cmd(tar: Option<PathBuf>, git: Option<String>, tag: Option<String>) -> Result<ExitCode> {
    if let Some(tar_path) = tar {
        return add_tar(&tar_path);
    }
    if let Some(url) = git {
        return add_git(&url, tag.as_deref());
    }
    anyhow::bail!("`rsl add` requires either --tar <path.rsp> or --git <url>");
}

fn add_tar(rsp: &Path) -> Result<ExitCode> {
    // 1. Inspect the manifest before extracting fully.
    let manifest_bytes = read_file_from_rsp(rsp, "package.toml")
        .with_context(|| format!("reading package.toml from {}", rsp.display()))?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)?;
    let manifest = Manifest::from_str(manifest_text)?;
    let registry = manifest.package.registry.clone().unwrap_or_else(|| "local".to_string());
    let version = Version::parse(&manifest.package.version)
        .ok_or_else(|| anyhow!("invalid version `{}`", manifest.package.version))?;

    // 2. Unpack to a temp directory, then move into the store atomically.
    let tmp = std::env::temp_dir().join(format!(
        "rsl-add-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp)?;
    let inner = unpack(rsp, &tmp)?;

    // Verify the package envelope before adopting the contents.
    if let Err(e) = rsl_crypto::verify_package(&inner) {
        let _ = std::fs::remove_dir_all(&tmp);
        anyhow::bail!("package signature rejected: {}", e);
    }

    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let dest = store.dest_for(&registry, &manifest.package.name, &version);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    std::fs::rename(&inner, &dest)?;
    let _ = std::fs::remove_dir_all(&tmp);
    println!(
        "added {}/{}@{} → {}",
        registry,
        manifest.package.name,
        version,
        dest.display(),
    );

    // 3. If a package.toml exists at cwd or an ancestor, record the dep.
    if let Some(root) = rsl_pkg::find_package_root(&std::env::current_dir()?) {
        let toml_path = root.join("package.toml");
        add_dependency(
            &toml_path,
            &manifest.package.name,
            &manifest.package.version,
            &registry,
        )?;
        println!("recorded dependency in {}", toml_path.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn add_git(url: &str, tag: Option<&str>) -> Result<ExitCode> {
    // P4 lives here. The minimum-viable plumbing: shell out to `git`, pack
    // the working tree, then route through add_tar.
    let tmp = std::env::temp_dir().join(format!("rsl-git-{}", std::process::id()));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    let status = std::process::Command::new("git")
        .arg("clone")
        .arg("--quiet")
        .arg(url)
        .arg(&tmp)
        .status()?;
    if !status.success() {
        anyhow::bail!("git clone failed");
    }
    let chosen_tag = match tag {
        Some(t) => t.to_string(),
        None => pick_latest_tag(&tmp)?,
    };
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&tmp)
        .arg("checkout")
        .arg("--quiet")
        .arg(&chosen_tag)
        .status()?;
    if !status.success() {
        anyhow::bail!("git checkout {} failed", chosen_tag);
    }
    // Inject `registry = "<derived>"` into the package.toml if missing.
    let manifest_path = tmp.join("package.toml");
    let mut manifest = Manifest::load(&manifest_path)?;
    if manifest.package.registry.is_none() {
        let reg = derive_registry_from_url(url);
        manifest.package.registry = Some(reg.clone());
        // Persist for the packed artifact.
        let s = std::fs::read_to_string(&manifest_path)?;
        let mut doc: toml_edit::DocumentMut = s.parse()?;
        if !doc.contains_key("package") {
            doc["package"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc["package"]["registry"] = toml_edit::value(reg);
        std::fs::write(&manifest_path, doc.to_string())?;
    }
    // Drop the .git dir so it doesn't bloat the .rsp.
    let _ = std::fs::remove_dir_all(tmp.join(".git"));

    let out_rsp = std::env::temp_dir().join(format!(
        "{}-{}.rsp",
        manifest.package.name, chosen_tag
    ));
    pack(&tmp, &out_rsp)?;
    add_tar(&out_rsp)
}

fn pick_latest_tag(repo: &Path) -> Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["tag", "-l"])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("git tag -l failed");
    }
    let tags: Vec<String> = std::str::from_utf8(&out.stdout)?
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut versioned: Vec<(Version, String)> = tags
        .into_iter()
        .filter_map(|t| Version::parse(&t).map(|v| (v, t)))
        .collect();
    versioned.sort_by(|a, b| b.0.cmp(&a.0));
    versioned
        .into_iter()
        .next()
        .map(|(_, t)| t)
        .ok_or_else(|| anyhow!("no semver-shaped tags in repo"))
}

pub fn install_cmd(pkg: &str, registry: Option<&str>, force: bool) -> Result<ExitCode> {
    let (pkg_name, requested_version) = parse_pkg_at(pkg);
    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let mut candidates = store.find(registry, pkg_name);
    if candidates.is_empty() {
        anyhow::bail!("no installed package `{}`; run `rsl add ...` first", pkg);
    }
    if let Some(v) = requested_version {
        candidates.retain(|e| e.version == v);
        if candidates.is_empty() {
            anyhow::bail!("no installed `{}@{}`", pkg_name, v);
        }
    }
    candidates.sort_by(|a, b| b.version.cmp(&a.version));
    let pick = candidates.into_iter().next().unwrap();
    let manifest = Manifest::load(&pick.path.join("package.toml"))?;
    match install(&manifest, &pick.registry, &pick.version, force) {
        Ok(written) => {
            for p in written {
                println!("installed shim {}", p.display());
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            eprintln!("{}", e);
            Ok(ExitCode::from(1))
        }
    }
}

pub fn uninstall_cmd(pkg: &str) -> Result<ExitCode> {
    let (pkg_name, _) = parse_pkg_at(pkg);
    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let cands = store.find(None, pkg_name);
    let pick = cands.into_iter().next().ok_or_else(|| anyhow!("not installed"))?;
    let manifest = Manifest::load(&pick.path.join("package.toml"))?;
    let removed = uninstall(&manifest)?;
    for p in removed {
        println!("removed {}", p.display());
    }
    Ok(ExitCode::SUCCESS)
}

pub fn module_cmd(pkg: &str, args: Vec<String>) -> Result<ExitCode> {
    let (pkg_name, requested_version) = parse_pkg_at(pkg);
    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let mut candidates = store.find(None, pkg_name);
    if let Some(v) = requested_version {
        candidates.retain(|e| e.version == v);
    }
    candidates.sort_by(|a, b| b.version.cmp(&a.version));
    let pick = candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("not installed: {}", pkg))?;
    let manifest = Manifest::load(&pick.path.join("package.toml"))?;
    let (_, rel) = manifest
        .entry
        .iter()
        .next()
        .ok_or_else(|| anyhow!("`{}` has no [entry] declared", pkg_name))?;
    let entry_path = pick.path.join(rel);
    let opts = RunOptions { args, no_sign: true, ..Default::default() };
    let code = run_single_file(entry_path, opts)?;
    let code: u8 = code.clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}

pub fn list_cmd() -> Result<ExitCode> {
    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let mut entries = store.scan();
    entries.sort_by(|a, b| {
        a.registry
            .cmp(&b.registry)
            .then(a.name.cmp(&b.name))
            .then(b.version.cmp(&a.version))
    });
    if entries.is_empty() {
        println!("(empty)  add packages with `rsl add --tar <path>` or `rsl add --git <url>`");
        return Ok(ExitCode::SUCCESS);
    }
    for e in entries {
        println!("{}/{}@v{}", e.registry, e.name, e.version);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn verify_cmd(target: &str) -> Result<ExitCode> {
    let p = PathBuf::from(target);
    if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("rsp") {
        let bytes = read_file_from_rsp(&p, "package.toml")?;
        let manifest = Manifest::from_str(std::str::from_utf8(&bytes)?)?;
        println!(
            "{}@{} (registry={})",
            manifest.package.name,
            manifest.package.version,
            manifest.package.registry.unwrap_or_else(|| "local".to_string()),
        );
        return Ok(ExitCode::SUCCESS);
    }
    // P5 will check `.rsig`. For now we just confirm the package is in-store.
    let store = Store::open_default().ok_or_else(|| anyhow!("no $HOME"))?;
    let cands = store.find(None, target);
    if cands.is_empty() {
        anyhow::bail!("`{}` is not installed", target);
    }
    for c in cands {
        println!("ok  {}/{}@v{}  ({})", c.registry, c.name, c.version, c.path.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn parse_pkg_at(s: &str) -> (&str, Option<Version>) {
    if let Some((name, ver)) = s.split_once('@') {
        (name, Version::parse(ver))
    } else {
        (s, None)
    }
}
