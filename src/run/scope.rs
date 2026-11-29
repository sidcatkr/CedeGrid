//! Per-script settings (003 US3, T059): `[run."<script>"]` entries and their profiles in the
//! nearest `cedegrid.toml`. This first version applies the flags over the task schema's
//! defaults only; the entry lookup takes its place behind the same functions.

use super::RunArgs;
use anyhow::{Context, Result, bail};
use std::path::Path;

/// One effective value and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Source {
    pub field: &'static str,
    pub value: String,
    /// `flag`, `default`, or the entry or profile that set it.
    pub from: String,
}

/// The run's effective settings: flags over the per-job entry over the schema's defaults.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub cpu_millicores: u64,
    pub ram_mib: u64,
    pub allocation_class: String,
    pub max_attempts: Option<u32>,
    pub gpu_vram_mib: Vec<String>,
    pub env: Vec<String>,
    pub modes: Vec<String>,
    pub threads: Option<String>,
    /// `--gpu`: a device index or `auto`.
    pub gpu: Option<String>,
    /// The one-line notice naming the entry that applied (FR-021), printed first.
    pub notice: Option<String>,
    pub sources: Vec<Source>,
}

/// A field's default, as the task schema states it.
fn default(field: &str) -> Result<&'static str> {
    crate::task_schema::FIELDS
        .iter()
        .find(|known| known.name == field)
        .map(|known| known.default)
        .with_context(|| format!("the task schema has no field {field}"))
}

/// The run's effective settings for `args` run from `cwd`.
pub fn resolve(args: &RunArgs, _cwd: &Path) -> Result<Resolved> {
    if let Some(profile) = &args.profile {
        bail!("no per-job entry has a profile named {profile}");
    }
    let mut sources = Vec::new();
    let mut pick = |field: &'static str, flag: Option<String>| -> Result<String> {
        let (value, from) = match flag {
            Some(value) => (value, "flag"),
            None => (default(field)?.to_owned(), "default"),
        };
        sources.push(Source {
            field,
            value: value.clone(),
            from: from.to_owned(),
        });
        Ok(value)
    };
    let cpu_millicores = pick("cpu_millicores", args.cpu_millicores.map(|v| v.to_string()))?
        .parse()
        .context("cpu_millicores")?;
    let ram_mib = pick("ram_mib", args.ram_mib.map(|v| v.to_string()))?
        .parse()
        .context("ram_mib")?;
    let allocation_class = pick("allocation_class", args.allocation_class.clone())?;
    Ok(Resolved {
        cpu_millicores,
        ram_mib,
        allocation_class,
        max_attempts: args.max_attempts,
        gpu_vram_mib: args.gpu_vram_mib.clone(),
        env: args.env.clone(),
        modes: args.modes.clone(),
        threads: args.threads.clone(),
        gpu: args.gpu.clone(),
        notice: None,
        sources,
    })
}

/// `--explain`: each effective value with its source, one per line.
pub fn explain_text(resolved: &Resolved) -> String {
    let rows: Vec<Vec<String>> = std::iter::once(vec![
        "SETTING".to_owned(),
        "VALUE".to_owned(),
        "FROM".to_owned(),
    ])
    .chain(resolved.sources.iter().map(|source| {
        vec![
            source.field.to_owned(),
            source.value.clone(),
            source.from.clone(),
        ]
    }))
    .collect();
    crate::explain::table(&rows, 0).join("\n")
}

/// `--explain --json`: the same as a list of `{field, value, from}`.
pub fn explain_json(resolved: &Resolved) -> serde_json::Value {
    serde_json::to_value(&resolved.sources).unwrap_or_default()
}

/// `--save`: writes the run's flags to its per-job entry and returns the notice naming it.
/// The 004 and 006 options are never stored.
pub fn save(args: &RunArgs, _cwd: &Path) -> Result<String> {
    if args.unprotected || args.admit_immediately {
        bail!(
            "ERR_CEDEGRID_UNPROTECTED_NOT_STORABLE: --unprotected and --admit-immediately are given per run and never saved"
        );
    }
    bail!("--save is not available in this build")
}
