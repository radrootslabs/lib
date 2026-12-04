use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const CONTRACT_PATH: &str = "contracts/releases/supply_chain.toml";
const DENY_PATH: &str = "deny.toml";
const SBOM_FILENAME: &str = "radroots-release-v1-sbom.json";

#[derive(Debug, Deserialize)]
struct Contract {
    schema_version: u16,
    spec_id: String,
    package_version: String,
    tools: Tools,
    sbom: Sbom,
    advisory_exception: Vec<AdvisoryException>,
    git_source: Vec<GitSource>,
    package: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Tools {
    cargo_deny: String,
    cargo_cyclonedx: String,
    cargo_vet: String,
}

#[derive(Debug, Deserialize)]
struct Sbom {
    format: String,
    spec_version: String,
    target: String,
    all_features: bool,
    source_date_epoch: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AdvisoryException {
    id: String,
    package: String,
    affected_version: String,
    introduced_by: String,
    classification: String,
    mitigation: String,
    remove_when: String,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    manifest_path: String,
}

#[derive(Debug, Deserialize)]
struct GitSource {
    url: String,
    revision: String,
    packages: Vec<String>,
    removal_when: String,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    name: String,
    version: String,
    manifest_path: PathBuf,
}

struct GeneratedSboms(Vec<PathBuf>);

impl Drop for GeneratedSboms {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn run(root: &Path) -> Result<(), String> {
    let contract = load(root)?;
    let expected = crate::catalog::public_packages(root)?;
    validate(root, &contract, expected.len())?;
    if contract
        .package
        .iter()
        .map(|p| &p.name)
        .collect::<BTreeSet<_>>()
        != expected.iter().collect()
    {
        return Err("supply-chain contract must match the current public allocation".to_owned());
    }
    verify_tools(&contract)?;
    let metadata = load_metadata(root)?;
    qualify_git_sources(root, &contract)?;
    qualify_dependencies(root, &contract)?;
    let sbom_hashes = qualify_sboms(root, &contract, &metadata)?;
    let provenance = build_provenance(root, &contract, &sbom_hashes)?;
    validate_provenance(&provenance, &contract)?;
    eprintln!(
        "qualified {} package supply chains; provenance sha256={}",
        contract.package.len(),
        sha256(&serde_json::to_vec(&provenance).map_err(|error| error.to_string())?)
    );
    Ok(())
}

fn load(root: &Path) -> Result<Contract, String> {
    let path = root.join(CONTRACT_PATH);
    let raw = fs::read_to_string(&path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    toml::from_str(&raw).map_err(|error| format!("failed to parse {}: {error}", path.display()))
}

fn validate(root: &Path, contract: &Contract, expected_packages: usize) -> Result<(), String> {
    if contract.schema_version != 1
        || contract.spec_id != "radroots.crates.release.v2"
        || contract.package_version != "0.1.0-alpha"
        || contract.tools.cargo_deny != "0.19.8"
        || contract.tools.cargo_cyclonedx != "0.5.9"
        || contract.tools.cargo_vet != "0.10.2"
        || contract.sbom.format != "json"
        || contract.sbom.spec_version != "1.5"
        || contract.sbom.target != "all"
        || !contract.sbom.all_features
        || contract.sbom.source_date_epoch != 0
    {
        return Err("invalid supply-chain qualification contract".to_owned());
    }

    let mut sources = BTreeSet::new();
    for source in &contract.git_source {
        let packages = source.packages.iter().collect::<BTreeSet<_>>();
        if !source.url.starts_with("https://github.com/")
            || source.url.contains(['?', '#', '@'])
            || source.revision.len() != 40
            || !source.revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            || source.removal_when.is_empty()
            || packages.is_empty()
            || packages.len() != source.packages.len()
            || packages.iter().any(|name| name.is_empty())
            || !sources.insert(&source.url)
        {
            return Err(
                "Git source contract requires unique immutable sources and packages".to_owned(),
            );
        }
    }

    let names = contract
        .package
        .iter()
        .map(|package| package.name.as_str())
        .collect::<BTreeSet<_>>();
    let manifests = contract
        .package
        .iter()
        .map(|package| package.manifest_path.as_str())
        .collect::<BTreeSet<_>>();
    if names.len() != expected_packages
        || names.len() != contract.package.len()
        || manifests.len() != contract.package.len()
    {
        return Err(format!(
            "supply-chain contract requires exactly {expected_packages} unique packages and manifests"
        ));
    }
    for package in &contract.package {
        let path = root.join(&package.manifest_path);
        let raw = fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let manifest: toml::Value = toml::from_str(&raw)
            .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
        let package_table = manifest
            .get("package")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| format!("{} has no package table", path.display()))?;
        let name = package_table.get("name").and_then(toml::Value::as_str);
        let version = package_table.get("version").and_then(toml::Value::as_str);
        if name != Some(package.name.as_str()) || version != Some(contract.package_version.as_str())
        {
            return Err(format!(
                "{} does not declare {} {}",
                path.display(),
                package.name,
                contract.package_version
            ));
        }
    }

    validate_exceptions(root, contract)
}

fn qualify_git_sources(root: &Path, contract: &Contract) -> Result<(), String> {
    let approved = contract
        .git_source
        .iter()
        .map(|source| (source.url.clone(), source.revision.clone()))
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let manifest = root.join("Cargo.toml");
    let raw = fs::read_to_string(&manifest)
        .map_err(|error| format!("failed to read {}: {error}", manifest.display()))?;
    let value = toml::from_str(&raw)
        .map_err(|error| format!("failed to parse {}: {error}", manifest.display()))?;
    inspect_git_dependencies(&value, &manifest, &approved, &mut seen)?;
    for entry in walkdir::WalkDir::new(root.join("crates")) {
        let entry = entry.map_err(|error| format!("failed to walk manifests: {error}"))?;
        if entry.file_name() != "Cargo.toml" {
            continue;
        }
        let raw = fs::read_to_string(entry.path())
            .map_err(|error| format!("failed to read {}: {error}", entry.path().display()))?;
        let manifest: toml::Value = toml::from_str(&raw)
            .map_err(|error| format!("failed to parse {}: {error}", entry.path().display()))?;
        inspect_git_dependencies(&manifest, entry.path(), &approved, &mut seen)?;
    }
    let deny_raw = fs::read_to_string(root.join(DENY_PATH))
        .map_err(|error| format!("failed to read {DENY_PATH}: {error}"))?;
    let deny = toml::from_str::<toml::Value>(&deny_raw)
        .map_err(|error| format!("failed to parse {DENY_PATH}: {error}"))?;
    let deny_git_sources = deny
        .get("sources")
        .and_then(|sources| sources.get("allow-git"))
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "deny.toml sources.allow-git is missing".to_owned())?
        .iter()
        .filter_map(toml::Value::as_str)
        .collect::<BTreeSet<_>>();
    let approved_urls = contract
        .git_source
        .iter()
        .map(|source| source.url.as_str())
        .collect::<BTreeSet<_>>();
    if deny_git_sources != approved_urls {
        return Err(
            "cargo-deny Git source authority differs from the exact-revision policy".to_owned(),
        );
    }
    let raw = fs::read_to_string(root.join("Cargo.lock"))
        .map_err(|error| format!("failed to read Cargo.lock: {error}"))?;
    qualify_locked_git_sources(&raw, &contract.git_source)
}

fn qualify_locked_git_sources(raw: &str, approved: &[GitSource]) -> Result<(), String> {
    let lock: toml::Value =
        toml::from_str(raw).map_err(|error| format!("failed to parse Cargo.lock: {error}"))?;
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "Cargo.lock contains no packages".to_owned())?;
    let mut seen = BTreeMap::<&str, BTreeSet<&str>>::new();
    for package in packages {
        let Some(source) = package
            .get("source")
            .and_then(toml::Value::as_str)
            .filter(|value| value.starts_with("git+"))
        else {
            continue;
        };
        let (url_and_query, commit) = source
            .rsplit_once('#')
            .ok_or_else(|| format!("Git lock source has no commit: {source}"))?;
        let (url, revision) = url_and_query
            .strip_prefix("git+")
            .and_then(|value| value.split_once("?rev="))
            .ok_or_else(|| format!("Git lock source is not exact-rev pinned: {source}"))?;
        let authority = approved
            .iter()
            .find(|entry| entry.url == url && entry.revision == revision);
        let name = package
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| "locked Git package has no name".to_owned())?;
        if commit != revision
            || authority.is_none_or(|entry| !entry.packages.iter().any(|p| p == name))
        {
            return Err(format!(
                "Git lock source is not approved and immutable: {source}"
            ));
        }
        seen.entry(url).or_default().insert(name);
    }
    for source in approved {
        let expected = source
            .packages
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if seen.get(source.url.as_str()) != Some(&expected) {
            return Err(format!(
                "approved Git package set is stale or incomplete: {}",
                source.url
            ));
        }
    }
    Ok(())
}

fn inspect_git_dependencies(
    value: &toml::Value,
    path: &Path,
    approved: &BTreeSet<(String, String)>,
    seen: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    match value {
        toml::Value::Table(table) => {
            if let Some(url) = table.get("git").and_then(toml::Value::as_str) {
                let revision = table.get("rev").and_then(toml::Value::as_str);
                if table.contains_key("branch")
                    || table.contains_key("tag")
                    || revision.is_none_or(|revision| {
                        revision.len() != 40
                            || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                {
                    return Err(format!(
                        "{} contains a branch, tag, or non-full Git revision",
                        path.display()
                    ));
                }
                let authority = (
                    url.to_owned(),
                    revision.expect("checked revision").to_owned(),
                );
                if !approved.contains(&authority) {
                    return Err(format!(
                        "{} contains unapproved Git source {url}",
                        path.display()
                    ));
                }
                seen.insert(authority);
            }
            for child in table.values() {
                inspect_git_dependencies(child, path, approved, seen)?;
            }
        }
        toml::Value::Array(values) => {
            for child in values {
                inspect_git_dependencies(child, path, approved, seen)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_exceptions(root: &Path, contract: &Contract) -> Result<(), String> {
    let expected = BTreeSet::from([
        "RUSTSEC-2024-0384".to_owned(),
        "RUSTSEC-2024-0421".to_owned(),
    ]);
    let actual = contract
        .advisory_exception
        .iter()
        .map(|exception| exception.id.clone())
        .collect::<BTreeSet<_>>();
    if actual != expected || actual.len() != contract.advisory_exception.len() {
        return Err("supply-chain advisory exceptions are not the exact approved set".to_owned());
    }
    for exception in &contract.advisory_exception {
        if exception.package.is_empty()
            || exception.affected_version.is_empty()
            || exception.introduced_by.is_empty()
            || exception.classification.is_empty()
            || exception.mitigation.is_empty()
            || exception.remove_when.is_empty()
        {
            return Err(format!("advisory exception {} is incomplete", exception.id));
        }
        let exact = match exception.id.as_str() {
            "RUSTSEC-2024-0384" => {
                exception.package == "instant"
                    && exception.affected_version == "0.1.13"
                    && exception.classification == "unmaintained"
                    && exception.remove_when == "nostr >=0.45.0 stable"
            }
            "RUSTSEC-2024-0421" => {
                exception.package == "idna"
                    && exception.affected_version == "0.5.0"
                    && exception.classification == "vulnerability"
                    && exception.remove_when == "nostr >=0.45.0 stable"
            }
            _ => false,
        };
        if !exact {
            return Err(format!(
                "advisory exception {} differs from its exact approved policy",
                exception.id
            ));
        }
    }

    let lock_raw = fs::read_to_string(root.join("Cargo.lock"))
        .map_err(|error| format!("failed to read Cargo.lock: {error}"))?;
    let lock: toml::Value = toml::from_str(&lock_raw)
        .map_err(|error| format!("failed to parse Cargo.lock: {error}"))?;
    let locked_packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "Cargo.lock contains no packages".to_owned())?;
    for exception in &contract.advisory_exception {
        let present = locked_packages.iter().any(|package| {
            package.get("name").and_then(toml::Value::as_str) == Some(exception.package.as_str())
                && package.get("version").and_then(toml::Value::as_str)
                    == Some(exception.affected_version.as_str())
        });
        if !present {
            return Err(format!(
                "advisory exception {} is stale because {} {} is absent from Cargo.lock",
                exception.id, exception.package, exception.affected_version
            ));
        }
    }
    let patched_url_present = locked_packages.iter().any(|package| {
        package.get("name").and_then(toml::Value::as_str) == Some("url")
            && package
                .get("version")
                .and_then(toml::Value::as_str)
                .and_then(|version| semver::Version::parse(version).ok())
                .is_some_and(|version| version >= semver::Version::new(2, 5, 4))
    });
    if !patched_url_present {
        return Err("the IDNA exception requires url 2.5.4 or newer in Cargo.lock".to_owned());
    }

    let deny_raw = fs::read_to_string(root.join(DENY_PATH))
        .map_err(|error| format!("failed to read {DENY_PATH}: {error}"))?;
    let deny: toml::Value = toml::from_str(&deny_raw)
        .map_err(|error| format!("failed to parse {DENY_PATH}: {error}"))?;
    let ignored = deny
        .get("advisories")
        .and_then(|value| value.get("ignore"))
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "deny.toml advisories.ignore is missing".to_owned())?
        .iter()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let expected_ignored = expected
        .iter()
        .filter(|id| id.starts_with("RUSTSEC-"))
        .cloned()
        .collect::<BTreeSet<_>>();
    if ignored != expected_ignored {
        return Err("deny.toml advisory ignores differ from the governed exceptions".to_owned());
    }

    let relay_source = root.join("crates/transport_nostr/src/relay.rs");
    if relay_source.exists() {
        let source = fs::read_to_string(&relay_source)
            .map_err(|error| format!("failed to read {}: {error}", relay_source.display()))?;
        if !source.contains("Url::parse(canonical)") {
            return Err(
                "the IDNA exception requires patched relay URL canonicalization".to_owned(),
            );
        }
    }
    Ok(())
}

fn verify_tools(contract: &Contract) -> Result<(), String> {
    verify_tool(
        &["deny", "--version"],
        "cargo-deny",
        &contract.tools.cargo_deny,
    )?;
    verify_tool(
        &["cyclonedx", "--version"],
        "cargo-cyclonedx",
        &contract.tools.cargo_cyclonedx,
    )?;
    verify_tool(
        &["vet", "--version"],
        "cargo-vet",
        &contract.tools.cargo_vet,
    )
}

fn verify_tool(args: &[&str], name: &str, expected: &str) -> Result<(), String> {
    let output = Command::new("cargo")
        .args(args)
        .output()
        .map_err(|error| format!("failed to start {name}: {error}"))?;
    if !output.status.success() {
        return Err(format!("{name} {expected} is required"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let installed = stdout
        .split_whitespace()
        .find_map(|value| semver::Version::parse(value).ok())
        .ok_or_else(|| format!("could not parse {name} version: {stdout}"))?;
    let expected = semver::Version::parse(expected)
        .map_err(|error| format!("invalid governed {name} version: {error}"))?;
    if installed != expected {
        return Err(format!("{name} {expected} is required, found {installed}"));
    }
    Ok(())
}

fn load_metadata(root: &Path) -> Result<Metadata, String> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--locked", "--no-deps"])
        .current_dir(root)
        .output()
        .map_err(|error| format!("failed to start cargo metadata: {error}"))?;
    if !output.status.success() {
        return Err("locked cargo metadata failed".to_owned());
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("failed to parse cargo metadata: {error}"))
}

fn qualify_dependencies(root: &Path, contract: &Contract) -> Result<(), String> {
    run_command(
        root,
        "cargo",
        vec!["vet", "--locked"],
        "cargo-vet policy failed",
    )?;
    for package in &contract.package {
        let manifest = root.join(&package.manifest_path);
        let common = [
            "deny",
            "-L",
            "error",
            "--manifest-path",
            manifest
                .to_str()
                .ok_or_else(|| "non-UTF-8 package manifest path".to_owned())?,
            "--all-features",
            "--locked",
            "check",
        ];
        qualify_advisories(root, &manifest, &package.name)?;
        run_command(
            root,
            "cargo",
            common
                .iter()
                .copied()
                .chain(["bans", "licenses", "sources"])
                .collect::<Vec<_>>(),
            &format!("dependency policy failed for {}", package.name),
        )?;
    }
    Ok(())
}

fn qualify_advisories(root: &Path, manifest: &Path, package: &str) -> Result<(), String> {
    let output = Command::new("cargo")
        .args([
            "deny",
            "--format",
            "json",
            "--log-level",
            "warn",
            "--manifest-path",
            manifest
                .to_str()
                .ok_or_else(|| "non-UTF-8 package manifest path".to_owned())?,
            "--all-features",
            "--locked",
            "check",
            "--allow",
            "advisory-not-detected",
            "advisories",
        ])
        .current_dir(root)
        .output()
        .map_err(|error| format!("failed to start cargo-deny: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "advisory qualification failed for {package}: {stdout}{stderr}"
        ));
    }

    validate_advisory_diagnostics(package, &stdout, &stderr)
}

fn validate_advisory_diagnostics(package: &str, stdout: &str, stderr: &str) -> Result<(), String> {
    for line in stdout.lines().chain(stderr.lines()) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if message.get("type").and_then(Value::as_str) != Some("diagnostic") {
            continue;
        }
        if message.get("fields").and_then(Value::as_object).is_none() {
            return Err("cargo-deny emitted a malformed diagnostic".to_owned());
        }
        return Err(format!(
            "unapproved cargo-deny diagnostic for {package}: {line}"
        ));
    }
    Ok(())
}

fn qualify_sboms(
    root: &Path,
    contract: &Contract,
    metadata: &Metadata,
) -> Result<BTreeMap<String, String>, String> {
    let mut paths = metadata
        .packages
        .iter()
        .map(|package| {
            package
                .manifest_path
                .parent()
                .expect("manifest has parent")
                .join(SBOM_FILENAME)
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    if let Some(path) = paths.iter().find(|path| path.exists()) {
        return Err(format!(
            "refusing to overwrite pre-existing SBOM {}",
            path.display()
        ));
    }
    let _generated = GeneratedSboms(paths);

    let status = Command::new("cargo")
        .args([
            "cyclonedx",
            "--quiet",
            "--manifest-path",
            "Cargo.toml",
            "--format",
            &contract.sbom.format,
            "--all-features",
            "--target",
            &contract.sbom.target,
            "--spec-version",
            &contract.sbom.spec_version,
            "--license-strict",
            "--license-accept-named",
            "MIT/Apache-2.0",
            "--license-accept-named",
            "Apache-2.0/MIT",
            "--license-accept-named",
            "Apache-2.0 / MIT",
            "--override-filename",
            "radroots-release-v1-sbom",
        ])
        .env(
            "SOURCE_DATE_EPOCH",
            contract.sbom.source_date_epoch.to_string(),
        )
        .current_dir(root)
        .status()
        .map_err(|error| format!("failed to start cargo-cyclonedx: {error}"))?;
    if !status.success() {
        return Err("CycloneDX SBOM generation failed".to_owned());
    }

    let by_name = metadata
        .packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect::<BTreeMap<_, _>>();
    let mut hashes = BTreeMap::new();
    for package in &contract.package {
        let metadata_package = by_name
            .get(package.name.as_str())
            .ok_or_else(|| format!("cargo metadata omitted {}", package.name))?;
        if metadata_package.version != contract.package_version {
            return Err(format!("{} metadata version drifted", package.name));
        }
        let path = metadata_package
            .manifest_path
            .parent()
            .expect("manifest has parent")
            .join(SBOM_FILENAME);
        let raw = fs::read(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let mut sbom: Value = serde_json::from_slice(&raw)
            .map_err(|error| format!("invalid SBOM {}: {error}", path.display()))?;
        validate_sbom(&sbom, &package.name, &contract.package_version)?;
        normalize_sbom(&mut sbom, root);
        hashes.insert(
            package.name.clone(),
            sha256(&serde_json::to_vec(&sbom).map_err(|error| error.to_string())?),
        );
    }
    Ok(hashes)
}

fn validate_sbom(sbom: &Value, name: &str, version: &str) -> Result<(), String> {
    let component = sbom
        .pointer("/metadata/component")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{name} SBOM has no root component"))?;
    if sbom.get("bomFormat").and_then(Value::as_str) != Some("CycloneDX")
        || sbom.get("specVersion").and_then(Value::as_str) != Some("1.5")
        || component.get("name").and_then(Value::as_str) != Some(name)
        || component.get("version").and_then(Value::as_str) != Some(version)
        || sbom
            .get("components")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        || sbom
            .get("dependencies")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return Err(format!(
            "{name} SBOM is incomplete or identifies the wrong package"
        ));
    }
    Ok(())
}

fn normalize_sbom(value: &mut Value, root: &Path) {
    normalize_sbom_value(value, root.to_string_lossy().as_ref());
}

fn normalize_sbom_value(value: &mut Value, root: &str) {
    match value {
        Value::Object(object) => {
            object.remove("serialNumber");
            for value in object.values_mut() {
                normalize_sbom_value(value, root);
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize_sbom_value(value, root);
            }
        }
        Value::String(string) if string.contains(root) => {
            *string = string.replace(root, "$REPOSITORY");
        }
        _ => {}
    }
}

fn build_provenance(
    root: &Path,
    contract: &Contract,
    sbom_hashes: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let revision = command_stdout(root, "git", &["rev-parse", "HEAD"])?;
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Git provenance revision is not a full commit ID".to_owned());
    }
    let lock = fs::read(root.join("Cargo.lock"))
        .map_err(|error| format!("failed to read Cargo.lock: {error}"))?;
    let packages = contract
        .package
        .iter()
        .map(|package| {
            json!({
                "name": package.name,
                "version": contract.package_version,
                "manifestPath": package.manifest_path,
                "sbomSha256": sbom_hashes.get(&package.name),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "schemaVersion": 1,
        "specId": contract.spec_id,
        "source": {
            "gitCommit": revision,
            "cargoLockSha256": sha256(&lock),
        },
        "tools": {
            "cargoDeny": contract.tools.cargo_deny,
            "cargoCyclonedx": contract.tools.cargo_cyclonedx,
        },
        "packages": packages,
        "advisoryExceptions": contract.advisory_exception,
    }))
}

fn validate_provenance(provenance: &Value, contract: &Contract) -> Result<(), String> {
    if provenance.get("schemaVersion").and_then(Value::as_u64) != Some(1)
        || provenance.get("specId").and_then(Value::as_str) != Some(contract.spec_id.as_str())
        || provenance
            .get("packages")
            .and_then(Value::as_array)
            .is_none_or(|packages| packages.len() != contract.package.len())
        || provenance
            .pointer("/source/cargoLockSha256")
            .and_then(Value::as_str)
            .is_none_or(|hash| hash.len() != 64)
    {
        return Err("generated supply-chain provenance is incomplete".to_owned());
    }
    Ok(())
}

fn run_command(root: &Path, program: &str, args: Vec<&str>, failure: &str) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .current_dir(root)
        .status()
        .map_err(|error| format!("failed to start {program}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(failure.to_owned())
    }
}

fn command_stdout(root: &Path, program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|error| format!("failed to start {program}: {error}"))?;
    if !output.status.success() {
        return Err(format!("{program} {} failed", args.join(" ")));
    }
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(|error| format!("{program} emitted non-UTF-8 output: {error}"))
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .to_path_buf()
    }

    #[test]
    fn current_contract_is_exact_and_exception_bound() {
        let root = root();
        let contract = load(&root).expect("contract");
        let packages = crate::catalog::public_packages(&root).expect("catalog");
        validate(&root, &contract, packages.len()).expect("valid contract");
        qualify_git_sources(&root, &contract).expect("exact direct and transitive Git sources");
    }

    #[test]
    fn advisory_policy_accepts_a_clean_result_and_refuses_any_diagnostic() {
        let package = "radroots_core";
        let log = r#"{"type":"log","fields":{"message":"checking advisories"}}"#;
        assert_eq!(
            validate_advisory_diagnostics(package, "advisories ok", log),
            Ok(())
        );

        let retired_yank = json!({
            "type": "diagnostic",
            "fields": {
                "code": "yanked",
                "graphs": [{"Krate": {"name":"spin", "version":"0.9.8"}}],
            },
        });
        let retired_yank = retired_yank.to_string();
        assert_eq!(
            validate_advisory_diagnostics(package, &retired_yank, ""),
            Err(format!(
                "unapproved cargo-deny diagnostic for {package}: {retired_yank}"
            ))
        );

        let other = r#"{"type":"diagnostic","fields":{"code":"unmaintained"}}"#;
        assert_eq!(
            validate_advisory_diagnostics(package, log, other),
            Err(format!(
                "unapproved cargo-deny diagnostic for {package}: {other}"
            ))
        );
        assert_eq!(
            validate_advisory_diagnostics(package, "", r#"{"type":"diagnostic"}"#),
            Err("cargo-deny emitted a malformed diagnostic".to_owned())
        );
    }

    #[test]
    fn locked_git_sources_reject_substitution_unpinned_refs_and_missing_packages() {
        let root = root();
        let contract = load(&root).unwrap();
        let raw = fs::read_to_string(root.join("Cargo.lock")).unwrap();
        qualify_locked_git_sources(&raw, &contract.git_source).unwrap();
        for replacement in [
            "git+https://github.com/unapproved/nostr?rev=de3031aa99986eb29b3f34580355f9a099e4c927#de3031aa99986eb29b3f34580355f9a099e4c927",
            "git+https://github.com/nostrdevkit/nostr.git?branch=master#de3031aa99986eb29b3f34580355f9a099e4c927",
            "git+https://github.com/nostrdevkit/nostr.git?rev=de3031aa99986eb29b3f34580355f9a099e4c927#0000000000000000000000000000000000000000",
        ] {
            let mut lock: toml::Value = toml::from_str(&raw).unwrap();
            let package = lock["package"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|p| p["name"].as_str() == Some("nostr-sdk"))
                .unwrap();
            package["source"] = replacement.into();
            assert!(
                qualify_locked_git_sources(&toml::to_string(&lock).unwrap(), &contract.git_source)
                    .is_err()
            );
        }
        for name in ["async-utility", "nostr-sdk"] {
            let mut lock: toml::Value = toml::from_str(&raw).unwrap();
            lock["package"]
                .as_array_mut()
                .unwrap()
                .retain(|p| p["name"].as_str() != Some(name));
            assert!(
                qualify_locked_git_sources(&toml::to_string(&lock).unwrap(), &contract.git_source)
                    .is_err()
            );
        }
        let mut lock: toml::Value = toml::from_str(&raw).unwrap();
        let package = lock["package"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["name"].as_str() == Some("async-utility"))
            .unwrap();
        package["name"] = "unapproved-package".into();
        assert!(
            qualify_locked_git_sources(&toml::to_string(&lock).unwrap(), &contract.git_source)
                .is_err()
        );
    }

    #[test]
    fn sbom_validation_rejects_wrong_identity() {
        let sbom = json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "metadata": {"component": {"name": "wrong", "version": "0.1.0-alpha"}},
            "components": [{}],
            "dependencies": [{}],
        });
        assert!(validate_sbom(&sbom, "radroots_core", "0.1.0-alpha").is_err());
    }

    #[test]
    fn normalization_removes_random_and_absolute_identity() {
        let mut sbom = json!({
            "serialNumber": "urn:uuid:random",
            "path": "/workspace/crate",
        });
        normalize_sbom(&mut sbom, Path::new("/workspace"));
        assert!(sbom.get("serialNumber").is_none());
        assert_eq!(
            sbom.get("path").and_then(Value::as_str),
            Some("$REPOSITORY/crate")
        );
    }
}
