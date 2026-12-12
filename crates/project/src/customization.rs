use anyhow::{Context as _, Result, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::sync::Arc;
use util::rel_path::RelPath;

pub const CUSTOMIZATION_PATH: &str = ".zed/customization.toml";

#[derive(Deserialize)]
struct CustomizationFile {
    hidden: Option<HiddenSettings>,
}

#[derive(Deserialize)]
struct HiddenSettings {
    #[serde(default = "util::serde::default_true")]
    enable: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    folders: Vec<String>,
}

#[derive(Default)]
pub struct ProjectCustomization {
    pub hidden: Option<Arc<HiddenRules>>,
}

pub struct HiddenRules {
    pub enable: bool,
    files: GlobSet,
    folders: GlobSet,
}

impl ProjectCustomization {
    pub fn parse(source: &str) -> Result<Self> {
        let file: CustomizationFile = toml::from_str(source)?;
        let hidden = file
            .hidden
            .filter(|hidden| !hidden.files.is_empty() || !hidden.folders.is_empty())
            .map(HiddenRules::compile)
            .transpose()?
            .map(Arc::new);
        Ok(Self { hidden })
    }
}

impl HiddenRules {
    fn compile(settings: HiddenSettings) -> Result<Self> {
        let compile = |patterns: Vec<String>| -> Result<GlobSet> {
            let mut builder = GlobSetBuilder::new();
            for pattern in patterns {
                ensure!(
                    !pattern.is_empty()
                        && !pattern.starts_with('/')
                        && !pattern.contains('\\')
                        && !pattern.split('/').any(|part| part == "..")
                        && pattern.as_bytes().get(1) != Some(&b':'),
                    "expected a project-relative glob with / separators: {pattern:?}"
                );
                builder.add(
                    GlobBuilder::new(&pattern)
                        .literal_separator(true)
                        .case_insensitive(!settings.case_sensitive)
                        .build()
                        .with_context(|| format!("invalid hidden pattern {pattern:?}"))?,
                );
            }
            Ok(builder.build()?)
        };
        Ok(Self {
            enable: settings.enable,
            files: compile(settings.files)?,
            folders: compile(settings.folders)?,
        })
    }

    pub fn matches(&self, path: &RelPath, is_dir: bool) -> bool {
        if path.is_empty() {
            return false;
        }
        let patterns = if is_dir { &self.folders } else { &self.files };
        patterns.is_match(path.as_unix_str())
    }

    pub fn hides(&self, path: &RelPath, is_dir: bool) -> bool {
        self.matches(path, is_dir)
            || path
                .ancestors()
                .skip(1)
                .any(|parent| self.matches(parent, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn customization_globs_are_root_relative_and_typed() -> Result<()> {
        let config = ProjectCustomization::parse(
            r#"
            [hidden]
            files = ["Cargo.lock", "src/*.rs", "**/*.{tmp,bak}"]
            folders = ["**/build", "target"]
            [another_section]
            value = true
        "#,
        )?;
        let rules = config.hidden.expect("rules");
        assert!(rules.enable);
        for name in [
            "cargo.LOCK",
            "src/file.rs",
            "x.tmp",
            "a/b.bak",
            "a/BUILD/x",
            "target/a/b",
        ] {
            assert!(rules.hides(RelPath::from_unix_str(name)?, false), "{name}");
        }
        for name in ["lib/Cargo.lock", "src/a/b.rs", "build", "lib/target/x"] {
            assert!(!rules.hides(RelPath::from_unix_str(name)?, false), "{name}");
        }
        assert!(!rules.hides(RelPath::from_unix_str("Cargo.lock")?, true));
        assert!(rules.hides(RelPath::from_unix_str("build")?, true));
        let config = ProjectCustomization::parse(
            "[hidden]\nenable=false\ncase_sensitive=true\nfiles=['X']",
        )?;
        let rules = config.hidden.expect("rules");
        assert!(!rules.enable);
        assert!(!rules.matches(RelPath::from_unix_str("x")?, false));
        assert!(rules.matches(RelPath::from_unix_str("X")?, false));
        assert!(ProjectCustomization::parse("[hidden]")?.hidden.is_none());
        for pattern in ["[", "../outside", "/absolute", "C:/absolute"] {
            assert!(
                ProjectCustomization::parse(&format!("[hidden]\nfiles=['{pattern}']")).is_err()
            );
        }
        Ok(())
    }
}
