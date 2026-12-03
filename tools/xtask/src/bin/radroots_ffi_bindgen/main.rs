//! Source-owned native generation; no hand-edited generated bindings.
use anyhow::{Context, Result, ensure};
use camino::Utf8PathBuf;
use clap::{Parser, Subcommand, ValueEnum};
use std::fs;
use uniffi_bindgen::bindings::{GenerateOptions, TargetLanguage};
use uniffi_bindgen::interface::AsType;

mod kotlin;
mod swift;

#[derive(Parser)]
#[command(version = "0.32.2+radroots-native-v2")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Generate from the actual multi-component native library.
    Generate {
        #[arg(long)]
        library: bool,
        source: Utf8PathBuf,
        #[arg(long, value_enum)]
        language: Language,
        #[arg(long)]
        out_dir: Utf8PathBuf,
        /// Stable unformatted output is required by the source-owned policy.
        #[arg(long)]
        no_format: bool,
    },
}
#[derive(Clone, Copy, ValueEnum)]
enum Language {
    Swift,
    Kotlin,
}

fn main() -> Result<()> {
    let Command::Generate {
        library: _,
        source,
        language,
        out_dir,
        no_format,
    } = Cli::parse().command;
    ensure!(no_format, "source-owned generation requires --no-format");
    ensure!(!out_dir.exists(), "output directory must be new");
    let staging = tempfile::tempdir().context("create generation staging")?;
    let stage = Utf8PathBuf::from_path_buf(staging.path().to_owned())
        .map_err(|_| anyhow::anyhow!("non-UTF8 generation staging"))?;
    uniffi_bindgen::bindings::generate(GenerateOptions {
        languages: vec![match language {
            Language::Swift => TargetLanguage::Swift,
            Language::Kotlin => TargetLanguage::Kotlin,
        }],
        source: source.clone(),
        out_dir: stage.clone(),
        format: false,
        ..Default::default()
    })?;
    {
        let components = uniffi_bindgen::library_mode::find_cis(
            &source,
            &uniffi_bindgen::EmptyCrateConfigSupplier,
        )?;
        for ci in components {
            if matches!(language, Language::Swift) {
                if ci.has_async_fns() {
                    let path = stage.join(format!("{}.swift", ci.namespace()));
                    let header =
                        fs::read_to_string(stage.join(format!("{}FFI.h", ci.namespace())))?;
                    let generated = swift::cancellation(&fs::read_to_string(&path)?, &header)?;
                    fs::write(path, generated)?;
                }
                continue;
            }
            let methods: Vec<_> = ci
                .object_definitions()
                .iter()
                .filter_map(|object| {
                    object
                        .methods()
                        .into_iter()
                        .find(|method| method.name() == "close")
                        .map(|method| (object.name().to_owned(), method.is_async()))
                })
                .collect();
            let mut messages = Vec::new();
            for error in ci
                .enum_definitions()
                .iter()
                .filter(|e| ci.is_name_used_as_error(e.name()))
            {
                for variant in error.variants() {
                    if let Some(field) = variant.fields().iter().find(|v| v.name() == "message") {
                        ensure!(
                            field.as_type() == uniffi_bindgen::interface::Type::String,
                            "unsupported native error message type"
                        );
                        messages.push((error.name().to_owned(), variant.name().to_owned()));
                    }
                }
            }
            if methods.is_empty() && messages.is_empty() {
                continue;
            }
            // This producer has no foreign renaming/package configuration. Fail
            // closed if its source-owned canonical package layout ever changes.
            let path = stage.join(format!("uniffi/{0}/{0}.kt", ci.namespace()));
            let original = fs::read_to_string(&path).context("read Kotlin component")?;
            let generated = kotlin::preserve_close(&original, &methods)?;
            let generated = kotlin::preserve_error_messages(&generated, &messages)?;
            fs::write(path, generated)?;
        }
    }
    copy_tree(&stage, &out_dir)?;
    Ok(())
}

fn copy_tree(source: &camino::Utf8Path, output: &camino::Utf8Path) -> Result<()> {
    fs::create_dir(output)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let destination = output.join(
            entry
                .file_name()
                .to_str()
                .context("non-UTF8 generated path")?,
        );
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let path = Utf8PathBuf::from_path_buf(entry.path())
                .map_err(|_| anyhow::anyhow!("non-UTF8 generated path"))?;
            copy_tree(&path, &destination)?;
        } else {
            ensure!(kind.is_file(), "unexpected generated entry type");
            fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_tree_preserves_generated_files_and_nested_packages() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(workspace.path()).expect("UTF-8 test directory");
        let stage = root.join("stage");
        let output = root.join("output");
        fs::create_dir_all(stage.join("uniffi/workspace"))?;
        fs::write(stage.join("workspace.swift"), b"Swift fixture\n")?;
        fs::write(
            stage.join("uniffi/workspace/workspace.kt"),
            b"Kotlin fixture\n",
        )?;

        copy_tree(&stage, &output)?;
        assert_eq!(
            fs::read(output.join("workspace.swift"))?,
            b"Swift fixture\n"
        );
        assert_eq!(
            fs::read(output.join("uniffi/workspace/workspace.kt"))?,
            b"Kotlin fixture\n"
        );
        assert!(copy_tree(&stage, &output).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_rejects_links_in_generated_output() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = camino::Utf8Path::from_path(workspace.path()).expect("UTF-8 test directory");
        let stage = root.join("stage");
        let output = root.join("output");
        let outside = root.join("outside");
        fs::create_dir(&stage)?;
        fs::write(&outside, b"outside the generated tree")?;
        std::os::unix::fs::symlink(&outside, stage.join("linked.swift"))?;

        let error = copy_tree(&stage, &output).expect_err("reject a staged symbolic link");
        assert_eq!(error.to_string(), "unexpected generated entry type");
        assert!(!output.join("linked.swift").exists());
        assert_eq!(fs::read(outside)?, b"outside the generated tree");
        Ok(())
    }
}
