//! `glide` — GlideAct from the terminal.
//!
//! Unlike closed desktop agents, every capability is scriptable:
//!
//! ```text
//! glide run "ouvre Safari et va sur github.com"
//! glide run --dry-run --observation fixtures/mail.json "envoie le brouillon"
//! glide observe --json
//! glide bench
//! glide doctor
//! ```

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use futures::StreamExt;
use glide_core::action::Action;
use glide_core::agent::{fastpath, Agent};
use glide_core::config::{Config, SttEngine};
use glide_core::events::{AgentEvent, UserCommand};
use glide_core::judge::FastJudge;
use glide_core::model::{ChatMessage, ModelEvent, ModelRequest};
use glide_core::observation::{Observation, ObserveOptions};
use glide_core::platform::{ActionSpeed, Actuator, Perception};
use glide_core::preferences::PreferenceStore;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncBufReadExt;

#[derive(Parser)]
#[command(
    name = "glide",
    version,
    about = "GlideAct: fast, model-agnostic computer-use agent"
)]
struct Cli {
    /// Config file (default: ~/.config/glideact/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Override the planner model (provider from config).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Disable the Jev fast path.
    #[arg(long, global = true)]
    no_fast: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a task.
    Run {
        task: String,
        /// Print actions instead of performing them.
        #[arg(long)]
        dry_run: bool,
        /// Use a recorded observation (JSON) instead of the live screen. Implies --dry-run.
        #[arg(long)]
        observation: Option<PathBuf>,
    },
    /// Print what the agent sees.
    Observe {
        #[arg(long)]
        json: bool,
        /// Also capture a screenshot and write it to this path.
        #[arg(long)]
        screenshot: Option<PathBuf>,
        #[arg(long, default_value_t = 400)]
        max_lines: usize,
        /// Scroll to the first element whose name contains this text.
        #[arg(long)]
        reveal: Option<String>,
        /// Set the slider found by `--reveal` to this value.
        #[arg(long, requires = "reveal")]
        set: Option<String>,
    },
    /// Show the fast-path decision for a request without acting.
    Decide {
        task: String,
        #[arg(long)]
        observation: Option<PathBuf>,
    },
    /// Measure observation, Jev and planner latency.
    Bench {
        #[arg(long, default_value_t = 5)]
        runs: usize,
        #[arg(long)]
        observation: Option<PathBuf>,
    },
    /// Show what was learned from your corrections, or delete a rule.
    Preferences {
        /// Number of the rule to delete, as listed.
        #[arg(long)]
        forget: Option<usize>,
    },
    /// Check permissions, API keys and connectivity.
    Doctor,
    /// Write the default config file.
    Init {
        #[arg(long)]
        force: bool,
    },
}

fn load_config(cli: &Cli) -> Result<Config> {
    let mut cfg = match &cli.config {
        Some(p) => Config::load(p)?,
        None => Config::load_or_default()?,
    };
    if let Some(m) = &cli.model {
        cfg.planner.model = m.clone();
    }
    if cli.no_fast {
        cfg.fast.enabled = false;
    }
    Ok(cfg)
}

fn judge(cfg: &Config) -> Result<Option<Arc<dyn FastJudge>>> {
    Ok(glide_jev::JevClient::from_config(&cfg.fast)?.map(|j| Arc::new(j) as Arc<dyn FastJudge>))
}

/// Replays one recorded observation.
struct StaticPerception(Observation);

#[async_trait]
impl Perception for StaticPerception {
    async fn observe(&self, _: ObserveOptions) -> glide_core::Result<Observation> {
        Ok(self.0.clone())
    }
}

/// Prints actions instead of performing them.
struct DryRunActuator;

#[async_trait]
impl Actuator for DryRunActuator {
    async fn perform(
        &self,
        action: &Action,
        obs: &Observation,
        _: ActionSpeed,
    ) -> glide_core::Result<()> {
        eprintln!("  (dry-run) {}", action.describe(Some(obs)));
        Ok(())
    }
}

fn load_observation(path: &PathBuf) -> Result<Observation> {
    let s = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    Ok(serde_json::from_str(&s)?)
}

fn perception(observation: &Option<PathBuf>) -> Result<Arc<dyn Perception>> {
    Ok(match observation {
        Some(p) => Arc::new(StaticPerception(load_observation(p)?)),
        None => glide_platform::native()?.perception,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let cfg = load_config(&cli)?;
    match &cli.cmd {
        Cmd::Run {
            task,
            dry_run,
            observation,
        } => run(cfg, task, *dry_run, observation).await,
        Cmd::Observe {
            json,
            screenshot,
            max_lines,
            reveal: Some(text),
            set,
        } => {
            let _ = (json, screenshot, max_lines);
            reveal(text, set).await
        }
        Cmd::Observe {
            json,
            screenshot,
            max_lines,
            reveal: None,
            ..
        } => observe(*json, screenshot, *max_lines).await,
        Cmd::Decide { task, observation } => decide(cfg, task, observation).await,
        Cmd::Bench { runs, observation } => bench(cfg, *runs, observation).await,
        Cmd::Preferences { forget } => preferences(*forget),
        Cmd::Doctor => doctor(cfg).await,
        Cmd::Init { force } => init(&cli, *force),
    }
}

fn preferences(forget: Option<usize>) -> Result<()> {
    let store = PreferenceStore::beside_config().context("no home directory")?;
    let all = store.load()?;
    if let Some(n) = forget {
        let p = n.checked_sub(1).and_then(|i| all.get(i));
        let p = p.with_context(|| format!("no rule number {n}"))?;
        store.forget(&p.rule)?;
        println!("forgotten: {}", p.rule);
        return Ok(());
    }
    if all.is_empty() {
        println!("nothing learned yet ({})", store.path().display());
    }
    for (i, p) in all.iter().enumerate() {
        let state = if p.learned {
            "followed"
        } else {
            "corrected once"
        };
        println!("{}. {}  ({state})", i + 1, p.rule);
    }
    Ok(())
}

async fn run(cfg: Config, task: &str, dry_run: bool, observation: &Option<PathBuf>) -> Result<()> {
    let planner = glide_models::build_model(&cfg.planner)?;
    let judge = judge(&cfg)?;
    let (perception, actuator): (Arc<dyn Perception>, Arc<dyn Actuator>) =
        if dry_run || observation.is_some() {
            (perception(observation)?, Arc::new(DryRunActuator))
        } else {
            let p = glide_platform::native()?;
            (p.perception, p.actuator)
        };
    eprintln!(
        "planner: {}  fast: {}",
        planner.id(),
        if judge.is_some() {
            cfg.fast.model.as_str()
        } else {
            "off"
        }
    );
    // A dry run leaves no trace.
    let store = PreferenceStore::beside_config().filter(|_| !dry_run);
    let agent = Arc::new(
        Agent::new(planner, judge, perception, actuator, Arc::new(cfg)).with_preferences(store),
    );
    agent.warm_up();
    let mut task = agent.start(task);
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        let ev = tokio::select! {
            ev = task.events.recv() => ev,
            _ = &mut ctrl_c => { task.send(UserCommand::Stop); continue; }
        };
        let Some(ev) = ev else { break };
        match ev {
            AgentEvent::Thinking { delta } => {
                eprint!("{delta}");
                let _ = std::io::stderr().flush();
            }
            AgentEvent::Action {
                step,
                description,
                route,
            } => {
                eprintln!("[{step}] {description}  ({route:?})");
            }
            AgentEvent::ActionFailed { description, error } => {
                eprintln!("  ✗ {description}: {error}")
            }
            AgentEvent::ConfirmationRequired {
                request_id,
                description,
                reason,
                purchase,
            } => {
                let how = if purchase {
                    "Type \"yes\" in full"
                } else {
                    "[y/N]"
                };
                eprint!("⚠ {description} — {reason}. Proceed? {how} ");
                let _ = std::io::stderr().flush();
                let line = stdin.next_line().await?.unwrap_or_default();
                let approved = match line.trim() {
                    "yes" | "oui" => true,
                    "y" | "Y" | "o" => !purchase,
                    _ => false,
                };
                task.send(UserCommand::Confirm {
                    request_id,
                    approved,
                });
            }
            AgentEvent::Question { question } => {
                eprint!("? {question}\n> ");
                let _ = std::io::stderr().flush();
                let line = stdin.next_line().await?.unwrap_or_default();
                task.send(UserCommand::Answer { text: line });
            }
            AgentEvent::PreferenceLearned { rule } => eprintln!("★ preference saved: {rule}"),
            // No screen to draw on here: say where it is.
            AgentEvent::PointOut { mark } => eprintln!(
                "◎ {:?} at ({:.0},{:.0} {:.0}x{:.0}){}",
                mark.shape,
                mark.x,
                mark.y,
                mark.width,
                mark.height,
                mark.label.map(|l| format!(": {l}")).unwrap_or_default()
            ),
            AgentEvent::ClearMarks => eprintln!("◎ marks cleared"),
            AgentEvent::Paused { reason } => eprintln!("⏸ {reason}"),
            AgentEvent::Resumed => eprintln!("▶ resumed"),
            AgentEvent::Metrics { metrics: m } => tracing::info!(
                "step {}: observe {} ms, jev {} ms, first action {} ms, model {} ms, act {} ms",
                m.step,
                m.observe_ms,
                m.judge_ms,
                m.first_action_ms,
                m.model_ms,
                m.act_ms
            ),
            AgentEvent::Finished {
                summary,
                steps,
                elapsed_ms,
                ..
            } => {
                eprintln!("✓ {steps} step(s), {elapsed_ms} ms");
                println!("{summary}");
            }
            AgentEvent::Failed { error } => bail!(error),
            AgentEvent::Stopped => eprintln!("■ stopped"),
            AgentEvent::Started { .. } | AgentEvent::Phase { .. } => {}
        }
    }
    Ok(())
}

/// Bring an element into sight and say where it went.
async fn reveal(text: &str, set: &Option<String>) -> Result<()> {
    let p = glide_platform::native()?;
    let obs = p.perception.observe(ObserveOptions::default()).await?;
    let named = |e: &&glide_core::observation::UiElement| {
        (set.is_none() || e.role == "slider") && e.name.as_deref().is_some_and(|n| n.contains(text))
    };
    let e = obs
        .beyond
        .iter()
        .find(named)
        .or_else(|| obs.elements.iter().find(named));
    let e = e.with_context(|| format!("nothing called `{text}`"))?;
    let t = Instant::now();
    let now = p.actuator.locate(e.id, &obs).await;
    println!(
        "{} (out of sight: {}): {:?} -> {:?} in {} ms",
        e.label(),
        obs.is_beyond(e.id),
        e.frame,
        now,
        t.elapsed().as_millis()
    );
    if let Some(value) = set {
        let action = Action::TypeText {
            text: value.clone(),
            target: Some(glide_core::action::Target::Element { element: e.id }),
            submit: false,
        };
        let t = Instant::now();
        let r = p.actuator.perform(&action, &obs, ActionSpeed::Fast).await;
        println!("set to {value}: {r:?} in {} ms", t.elapsed().as_millis());
    }
    Ok(())
}

async fn observe(json: bool, screenshot: &Option<PathBuf>, max_lines: usize) -> Result<()> {
    let p = glide_platform::native()?;
    let obs = p
        .perception
        .observe(ObserveOptions {
            screenshot: screenshot.is_some(),
            ..Default::default()
        })
        .await?;
    if let (Some(path), Some(shot)) = (screenshot, &obs.screenshot) {
        std::fs::write(path, &shot.data)?;
        eprintln!(
            "screenshot: {} ({}x{})",
            path.display(),
            shot.width,
            shot.height
        );
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&obs)?);
    } else {
        print!("{}", obs.to_compact_text(max_lines));
    }
    print!("{}", obs.beyond_text(max_lines));
    eprintln!(
        "{} elements, {} out of sight, in {} ms",
        obs.elements.len(),
        obs.beyond.len(),
        obs.capture_ms
    );
    Ok(())
}

async fn decide(cfg: Config, task: &str, observation: &Option<PathBuf>) -> Result<()> {
    let Some(judge) = judge(&cfg)? else {
        bail!("Jev is disabled or {} is not set", cfg.fast.api_key_env)
    };
    let obs = perception(observation)?
        .observe(ObserveOptions::default())
        .await?;
    let t = Instant::now();
    let answers = judge
        .judge(&fastpath::state(task, &obs), fastpath::questions(&obs))
        .await?;
    let ms = t.elapsed().as_millis();
    for (k, a) in &answers {
        println!("{k}: {a:?}");
    }
    match fastpath::interpret(&answers, cfg.fast.fast_path_min_confidence) {
        Some(d) => println!(
            "→ fast path: {} (confidence {:.2})",
            d.action.describe(Some(&obs)),
            d.confidence
        ),
        None => println!("→ planner"),
    }
    eprintln!("jev: {ms} ms");
    Ok(())
}

fn stats(mut v: Vec<u128>) -> String {
    if v.is_empty() {
        return "-".into();
    }
    v.sort_unstable();
    format!(
        "p50 {} ms, min {} ms, max {} ms",
        v[v.len() / 2],
        v[0],
        v[v.len() - 1]
    )
}

async fn bench(cfg: Config, runs: usize, observation: &Option<PathBuf>) -> Result<()> {
    let perception = perception(observation)?;
    let mut obs_t = vec![];
    let mut obs = Observation::default();
    for _ in 0..runs {
        let t = Instant::now();
        obs = perception.observe(ObserveOptions::default()).await?;
        obs_t.push(t.elapsed().as_millis());
    }
    println!(
        "observe ({} elements): {}",
        obs.elements.len(),
        stats(obs_t)
    );

    if let Some(judge) = judge(&cfg)? {
        judge.warm_up().await;
        let mut t_j = vec![];
        for _ in 0..runs {
            let t = Instant::now();
            judge
                .judge(
                    &fastpath::state("click the first button", &obs),
                    fastpath::questions(&obs),
                )
                .await?;
            t_j.push(t.elapsed().as_millis());
        }
        println!("jev fast-path batch: {}", stats(t_j));
    } else {
        println!("jev: skipped ({} not set)", cfg.fast.api_key_env);
    }

    let planner = glide_models::build_model(&cfg.planner)?;
    planner.warm_up().await;
    let mut ttft = vec![];
    for _ in 0..runs.min(3) {
        let req = ModelRequest {
            system: "Reply with one word.".into(),
            messages: vec![ChatMessage::user_text("ping")],
            tools: vec![],
            max_tokens: 16,
            temperature: None,
        };
        let t = Instant::now();
        let mut s = planner.stream(req).await?;
        while let Some(ev) = s.next().await {
            if matches!(ev?, ModelEvent::TextDelta(_) | ModelEvent::Done { .. }) {
                ttft.push(t.elapsed().as_millis());
                break;
            }
        }
    }
    println!(
        "planner {} time-to-first-token: {}",
        planner.id(),
        stats(ttft)
    );
    Ok(())
}

async fn doctor(cfg: Config) -> Result<()> {
    let ok = |b: bool| if b { "✓" } else { "✗" };
    match glide_platform::native() {
        Ok(p) => {
            let perms = p.permissions.check();
            println!("{} accessibility", ok(perms.accessibility));
            println!("{} screen recording", ok(perms.screen_recording));
            println!("{} microphone", ok(perms.microphone));
            if !(perms.accessibility && perms.screen_recording) {
                p.permissions.request();
                println!(
                    "  → grant the missing permissions in System Settings › Privacy & Security"
                );
            }
        }
        Err(e) => println!("✗ platform: {e}"),
    }
    let key = |env: &Option<String>| {
        env.as_deref()
            .map(|e| (e.to_string(), std::env::var(e).is_ok()))
    };
    match key(&cfg.planner.api_key_env) {
        Some((env, set)) => println!("{} planner key ({env})", ok(set)),
        None => println!("✓ planner: no key needed"),
    }
    println!(
        "{} Jev key ({})",
        ok(std::env::var(&cfg.fast.api_key_env).is_ok()),
        cfg.fast.api_key_env
    );
    if cfg.voice.stt.engine == SttEngine::Local {
        if let Some(model) = cfg.voice.stt.model_file() {
            println!("{} speech model {}", ok(model.is_file()), model.display());
        }
    }
    if let Some((env, set)) = key(&cfg.voice.stt.key_name().map(String::from)) {
        println!("{} speech-to-text key ({env})", ok(set));
    }
    match glide_models::build_model(&cfg.planner) {
        Ok(m) => {
            let t = Instant::now();
            m.warm_up().await;
            println!(
                "✓ planner {} reachable in {} ms",
                m.id(),
                t.elapsed().as_millis()
            );
        }
        Err(e) => println!("✗ planner: {e}"),
    }
    if let Some(j) = judge(&cfg)? {
        let t = Instant::now();
        j.warm_up().await;
        println!("✓ Jev reachable in {} ms", t.elapsed().as_millis());
    }
    Ok(())
}

fn init(cli: &Cli, force: bool) -> Result<()> {
    let path = cli
        .config
        .clone()
        .or_else(Config::default_path)
        .context("no home directory")?;
    if path.exists() && !force {
        bail!("{} already exists (use --force)", path.display());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, include_str!("../../../config.example.toml"))?;
    println!("wrote {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_loads_and_fast_path_questions_build() {
        let obs = load_observation(&PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/mail.json"
        )))
        .unwrap();
        assert_eq!(obs.app.as_ref().unwrap().name, "Mail");
        let q = fastpath::questions(&obs);
        assert!(q.contains_key("element"));
        assert!(obs.to_compact_text(100).contains("[2] button \"Send\""));
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from(["glide", "run", "--dry-run", "ouvre Safari"]).unwrap();
        Cli::try_parse_from(["glide", "--model", "gpt-5.2", "bench", "--runs", "3"]).unwrap();
    }
}
