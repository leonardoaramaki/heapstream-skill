//! Probe presets: named lists of methods to hook for one bottleneck family,
//! embedded as TOML (`cli/presets/*.toml`) and also loadable from a path so
//! project extensions can ship their own. The agent never sees presets —
//! each target becomes one `PROBE_ADD` line.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub const EMBEDDED: &[(&str, &str)] = &[
    ("jank", include_str!("../presets/jank.toml")),
    ("looper", include_str!("../presets/looper.toml")),
    ("coroutines", include_str!("../presets/coroutines.toml")),
    ("db", include_str!("../presets/db.toml")),
    ("network", include_str!("../presets/network.toml")),
    ("lists", include_str!("../presets/lists.toml")),
    ("compose", include_str!("../presets/compose.toml")),
    (
        "compose-discover",
        include_str!("../presets/compose-discover.toml"),
    ),
    ("startup", include_str!("../presets/startup.toml")),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReportKind {
    #[default]
    Histogram,
    Timeline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShowKind {
    String,
    Class,
    Tag,
}

impl ShowKind {
    /// The agent's `argfmt` kind token.
    pub fn argfmt(self) -> &'static str {
        match self {
            ShowKind::String => "str",
            ShowKind::Class => "class",
            ShowKind::Tag => "tag",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShowArg {
    /// Index into the agent's args array (receiver = 0 for instance methods).
    pub index: usize,
    #[serde(rename = "as")]
    pub kind: ShowKind,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetSpec {
    pub class: String,
    pub method: String,
    #[serde(default)]
    pub sig: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub slow_ms: Option<f64>,
    #[serde(default)]
    pub fingerprint: bool,
    #[serde(default)]
    pub argsfp: bool,
    #[serde(default)]
    pub stack: Option<u32>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub show_args: Vec<ShowArg>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Preset {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub report: ReportKind,
    #[serde(rename = "target", default)]
    pub targets: Vec<TargetSpec>,
}

/// Global knobs from the command line applied to every target.
#[derive(Debug, Clone, Copy, Default)]
pub struct Overrides {
    /// Replaces each target's slow threshold when set.
    pub slow_ms: Option<f64>,
    pub alloc: bool,
    pub sample: u32,
}

impl TargetSpec {
    /// A bare `--target Class.method[:sig]` spec with sensible defaults.
    pub fn from_cli(spec: &str) -> Result<TargetSpec> {
        let (path, sig) = match spec.split_once(':') {
            Some((p, s)) => (p, Some(s.to_string())),
            None => (spec, None),
        };
        let Some((class, method)) = path.rsplit_once('.') else {
            bail!("--target expects Class.method[:sig], got {spec:?}");
        };
        if class.is_empty() || method.is_empty() {
            bail!("--target expects Class.method[:sig], got {spec:?}");
        }
        Ok(TargetSpec {
            class: class.to_string(),
            method: method.to_string(),
            sig,
            label: None,
            slow_ms: None,
            fingerprint: false,
            argsfp: false,
            stack: Some(12),
            optional: false,
            show_args: Vec::new(),
        })
    }

    pub fn label(&self) -> String {
        self.label.clone().unwrap_or_else(|| {
            let short = self.class.rsplit('.').next().unwrap_or(&self.class);
            format!("{short}.{}", self.method)
        })
    }

    pub fn slow_us(&self, o: &Overrides) -> u64 {
        let ms = o.slow_ms.or(self.slow_ms).unwrap_or(16.0);
        (ms * 1000.0).round().max(0.0) as u64
    }

    /// The `PROBE_ADD` line for this target.
    pub fn probe_add_cmd(&self, o: &Overrides) -> String {
        let mut cmd = format!("PROBE_ADD {} {}", self.class, self.method);
        if let Some(sig) = &self.sig {
            cmd.push_str(&format!(" sig={sig}"));
        }
        cmd.push_str(&format!(" slow_us={}", self.slow_us(o)));
        if self.fingerprint {
            cmd.push_str(" fp=1");
        }
        if self.argsfp {
            cmd.push_str(" argsfp=1");
        }
        if let Some(depth) = self.stack.filter(|d| *d > 0) {
            cmd.push_str(&format!(" stack={depth}"));
        }
        if o.alloc {
            cmd.push_str(" alloc=1");
        }
        if o.sample > 1 {
            cmd.push_str(&format!(" sample={}", o.sample));
        }
        for a in &self.show_args {
            cmd.push_str(&format!(" argfmt={}:{}", a.index, a.kind.argfmt()));
        }
        // Labels travel as one token; the agent turns '_' back into spaces.
        let label: String = self
            .label()
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c })
            .collect();
        cmd.push_str(&format!(" label={label}"));
        cmd
    }
}

pub fn parse(text: &str) -> Result<Preset> {
    let p: Preset = toml::from_str(text).context("invalid preset TOML")?;
    if p.name.is_empty() {
        bail!("preset has no name");
    }
    if p.targets.is_empty() {
        bail!("preset {:?} has no [[target]] entries", p.name);
    }
    Ok(p)
}

/// Resolve `--preset NAME` (embedded) or `--preset path/to/file.toml`.
pub fn load(name_or_path: &str) -> Result<Preset> {
    if let Some((_, text)) = EMBEDDED.iter().find(|(n, _)| *n == name_or_path) {
        return parse(text);
    }
    let looks_like_path = name_or_path.contains('/') || name_or_path.ends_with(".toml");
    if looks_like_path {
        let text = std::fs::read_to_string(name_or_path)
            .with_context(|| format!("reading preset {name_or_path}"))?;
        return parse(&text).with_context(|| format!("preset {name_or_path}"));
    }
    let names: Vec<&str> = EMBEDDED.iter().map(|(n, _)| *n).collect();
    bail!(
        "unknown preset {name_or_path:?} (built-in: {}; or pass a .toml path)",
        names.join(", ")
    )
}

pub fn embedded() -> Vec<Preset> {
    EMBEDDED.iter().filter_map(|(_, t)| parse(t).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_embedded_preset_parses() {
        for (name, text) in EMBEDDED {
            let p = parse(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(&p.name, name);
            assert!(!p.targets.is_empty(), "{name} has targets");
            for t in &p.targets {
                assert!(!t.class.is_empty() && !t.method.is_empty());
            }
        }
        assert_eq!(embedded().len(), EMBEDDED.len());
    }

    #[test]
    fn probe_add_line_carries_options() {
        let p = load("db").unwrap();
        let room = &p.targets[0];
        let cmd = room.probe_add_cmd(&Overrides {
            slow_ms: None,
            alloc: true,
            sample: 5,
        });
        assert_eq!(
            cmd,
            "PROBE_ADD androidx.room.RoomDatabase query slow_us=8000 fp=1 stack=8 alloc=1 sample=5 argfmt=1:str label=Room_query"
        );
        let cmd = room.probe_add_cmd(&Overrides {
            slow_ms: Some(2.5),
            ..Default::default()
        });
        assert!(cmd.contains(" slow_us=2500 "));
    }

    #[test]
    fn cli_target_parses() {
        let t = TargetSpec::from_cli("com.app.ui.MainScreenKt.MainScreen").unwrap();
        assert_eq!(t.class, "com.app.ui.MainScreenKt");
        assert_eq!(t.method, "MainScreen");
        assert_eq!(t.label(), "MainScreenKt.MainScreen");
        let t = TargetSpec::from_cli("a.B.c:(I)V").unwrap();
        assert_eq!(t.sig.as_deref(), Some("(I)V"));
        assert!(TargetSpec::from_cli("nodots").is_err());
        assert!(load("nope").is_err());
    }
}
