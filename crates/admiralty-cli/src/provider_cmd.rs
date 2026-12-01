//! `admiralty provider {probe,smoke}` subcommands.

use admiralty_harness::smoke::{
    SmokeOptions, probe_adapters, probe_registry_models, run_provider_smoke,
};
use admiralty_runtime::{
    models::{ModelRegistry, Provider, RegistryFile},
    providers::adapter::{AdapterRegistry, PermissionProfile},
};
use clap::Subcommand;
use serde_json::json;
use std::{error::Error, fs, path::PathBuf, sync::Arc, time::Duration};

type ProviderResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Subcommand)]
pub enum ProviderCommand {
    /// Probe installed provider CLIs (`--version` / `--help` only; zero model turns or credential reads).
    Probe {
        /// Optional model registry JSON file to probe configured models instead of PATH defaults.
        #[arg(long)]
        registry: Option<PathBuf>,
        /// Probe all standard provider adapters on PATH (default when `--registry` is omitted).
        #[arg(long)]
        all: bool,
        /// Optional single provider name (`codex_cli`, `claude_cli`, `agy_cli`, `grok_cli`, `opencode_local`, `opencode_ssh`, `openai_compatible`).
        #[arg(long)]
        provider: Option<String>,
        /// Per-probe subprocess timeout in seconds.
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=120))]
        timeout_secs: u64,
    },
    /// Run a throwaway-repository end-to-end worker smoke test for one configured model profile.
    Smoke {
        /// Path to the model registry JSON file (either private `RegistryFile` or readable JSON fixture).
        #[arg(long)]
        registry: PathBuf,
        /// Configured model ID inside `--registry`.
        #[arg(long)]
        model: String,
        /// Reasoning effort level (defaults to model's configured effort or `low`).
        #[arg(long)]
        effort: Option<String>,
        /// Optional budget cap in USD passed to adapters that support `--max-budget-usd`.
        #[arg(long, default_value_t = 0.50)]
        max_usd: f64,
        /// Wall-clock deadline in seconds.
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(5..=1800))]
        deadline_secs: u64,
        /// Allow running a `fake` provider model profile for offline smoke tests.
        #[arg(long)]
        allow_fake: bool,
    },
}

fn parse_provider_filter(name: &str) -> Result<Provider, Box<dyn Error + Send + Sync>> {
    match name {
        "codex" | "codex_cli" => Ok(Provider::CodexCli),
        "claude" | "claude_cli" => Ok(Provider::ClaudeCli),
        "agy" | "agy_cli" => Ok(Provider::AgyCli),
        "grok" | "grok_cli" => Ok(Provider::GrokCli),
        "opencode" | "opencode_local" => Ok(Provider::OpencodeLocal),
        "opencode_ssh" => Ok(Provider::OpencodeSsh),
        "openai_compatible" => Ok(Provider::OpenaiCompatible),
        "fake" => Ok(Provider::Fake),
        other => Err(format!("unknown provider `{other}`").into()),
    }
}

fn load_registry(path: &PathBuf) -> ProviderResult<ModelRegistry> {
    if let Ok(rf) = RegistryFile::new(path)
        && let Ok(reg) = rf.read()
    {
        return Ok(reg);
    }
    let raw = fs::read_to_string(path)?;
    let reg: ModelRegistry = serde_json::from_str(&raw)?;
    reg.validate()?;
    Ok(reg)
}

pub fn run(command: ProviderCommand) -> ProviderResult<()> {
    match command {
        ProviderCommand::Probe {
            registry,
            all: _,
            provider,
            timeout_secs,
        } => {
            let timeout = Duration::from_secs(timeout_secs);
            let adapters = AdapterRegistry::standard();
            let output = if let Some(reg_path) = registry {
                let reg = load_registry(&reg_path)?;
                let entries = probe_registry_models(&reg, &adapters, timeout);
                json!({
                    "mode": "registry",
                    "registry": reg_path,
                    "models": entries,
                })
            } else {
                let filter = provider.as_deref().map(parse_provider_filter).transpose()?;
                let reports = probe_adapters(&adapters, filter.as_ref(), timeout);
                json!({
                    "mode": "adapters",
                    "adapters": reports,
                })
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            Ok(())
        }
        ProviderCommand::Smoke {
            registry,
            model,
            effort,
            max_usd,
            deadline_secs,
            allow_fake,
        } => {
            if !max_usd.is_finite() || !(0.0..=100.0).contains(&max_usd) {
                return Err("--max-usd must be finite and in 0.0..=100.0".into());
            }
            let reg = load_registry(&registry)?;
            let spec = reg
                .models
                .iter()
                .find(|m| m.id == model)
                .ok_or_else(|| format!("model `{model}` not found in {}", registry.display()))?
                .clone();
            if spec.provider == Provider::Fake && !allow_fake {
                return Err("provider `fake` requires explicit --allow-fake flag".into());
            }
            let adapters = if allow_fake {
                Arc::new(AdapterRegistry::standard().with_fake())
            } else {
                Arc::new(AdapterRegistry::standard())
            };
            let chosen_effort = effort
                .or_else(|| spec.effort.clone())
                .unwrap_or_else(|| "low".into());
            let max_budget_microusd = Some((max_usd * 1_000_000.0).round() as u64);
            let report = run_provider_smoke(
                &spec,
                adapters,
                SmokeOptions {
                    effort: chosen_effort,
                    max_budget_microusd,
                    deadline: Duration::from_secs(deadline_secs),
                    permissions: PermissionProfile::WorkspaceWrite,
                    allow_bypass: false,
                    ..SmokeOptions::default()
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.check_passed {
                return Err(format!(
                    "provider smoke failed verification check (exit_class={:?})",
                    report.exit_class
                )
                .into());
            }
            Ok(())
        }
    }
}
