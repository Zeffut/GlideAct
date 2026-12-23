//! `glideact --bench LOG`: the agent without its windows, driven by a script
//! that sends one JSON command per line on stdin and reads events on stdout.
//! Only in builds with the `bench` feature (see `scripts/banc/`): it is the
//! app itself, so what it measures is what the user gets.

use glide_core::action::{Action, Target};
use glide_core::agent::{Agent, TaskHandle};
use glide_core::config::Config;
use glide_core::events::{AgentEvent, UserCommand};
use glide_core::judge::{FastJudge, Question};
use glide_core::observation::{Observation, ObserveOptions, Rect, Screenshot, UiElement};
use glide_core::platform::{ActionSpeed, Actuator, Perception};
use glide_core::purchase;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncBufReadExt;

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Cmd {
    /// Start a task; `listening`: on the first words of a sentence.
    Start {
        goal: String,
        #[serde(default)]
        listening: bool,
        /// `goal` is all they said before going quiet.
        #[serde(default)]
        pause: bool,
    },
    /// Anything the overlay could send to the running task.
    User { command: UserCommand },
    /// What is on the screen now.
    Observe,
    /// Press keys, only while the front window's title starts with `title`.
    Press { title: String, keys: Vec<String> },
    /// Ask the fast model yes/no questions about a text, to tune their wording.
    Judge {
        state: String,
        questions: Vec<String>,
    },
    /// Forget the earlier requests: a new agent, possibly with another model,
    /// or looking at a recorded screen, on which nothing is done.
    Reset {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        fast: Option<bool>,
        #[serde(default)]
        screen: Option<PathBuf>,
        #[serde(default)]
        shot: Option<PathBuf>,
    },
}

/// A recorded screen. Of what is done on it, only the choices show: a box or
/// a radio button that is ticked, an option taken once more with its "+".
struct Paper(Mutex<Observation>, Option<Screenshot>);

impl Paper {
    fn now(&self) -> std::sync::MutexGuard<'_, Observation> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where the rows that were out of sight are put, one under the other.
const ROWS_FROM: f64 = 2000.0;

fn row_of(e: &mut UiElement, y: f64) {
    let left = if e.role == "text" { 742.0 } else { 700.0 };
    (e.frame.x, e.frame.y, e.frame.h) = (left, y, 24.0);
}

/// The page scrolled to an element that was out of sight, with its "+" if it
/// is the name of an option that has one.
fn scroll_to(o: &mut Observation, element: u32) {
    let Some(at) = o.beyond.iter().position(|e| e.id == element) else {
        return;
    };
    // The options without a control of their own are the ones with a "+", left
    // out of the listing. Their neighbours come into sight with them.
    let option = |o: &Observation, i: usize| {
        let name = &o.beyond[i].name;
        o.beyond[i].role == "text" && !o.beyond.iter().any(|e| e.role != "text" && e.name == *name)
    };
    let (from, to) = match option(o, at) {
        true => (at.saturating_sub(2), (at + 3).min(o.beyond.len())),
        false => (at, at + 1),
    };
    let plus = (from..to).map(|i| option(o, i)).collect::<Vec<_>>();
    let rows: Vec<UiElement> = o.beyond.drain(from..to).collect();
    for (mut e, plus) in rows.into_iter().zip(plus) {
        let y = ROWS_FROM + 40.0 * o.elements.len() as f64;
        row_of(&mut e, y);
        if plus {
            let mut button = e.clone();
            button.id += 1000;
            (button.role, button.name) = ("button".into(), Some("Augmenter".into()));
            button.frame.x = 1210.0;
            button.frame.w = 30.0;
            o.elements.push(button);
        }
        o.elements.push(e);
    }
    o.name_rows();
}

fn says(e: &UiElement, word: &str) -> bool {
    e.name.as_deref().is_some_and(|n| n.contains(word))
}

fn choose(o: &mut Observation, id: u32) {
    let Some(i) = o.elements.iter().position(|e| e.id == id) else {
        return;
    };
    match o.elements[i].role.as_str() {
        // Added to the basket: the dialog closes.
        "button" if o.dialog.is_some() && says(&o.elements[i], "commande") => {
            // Refused without the choices it requires.
            let ticked = |e: &UiElement| e.role == "radio" && e.value.as_deref() == Some("1");
            if !o.elements.iter().any(ticked) {
                return;
            }
            let mut told = o.elements[i].clone();
            told.role = "text".into();
            told.name = Some("Ajouté au panier : 1 article".into());
            told.parent = None;
            o.elements = vec![told];
            o.beyond.clear();
            o.dialog = None;
        }
        "radio" => o.elements[i].value = Some("1".into()),
        "checkbox" => {
            let on = o.elements[i].value.as_deref() == Some("1");
            o.elements[i].value = Some(if on { "0" } else { "1" }.into());
        }
        "button" if o.elements[i].name.as_deref() == Some("Réduire") => {
            let count = id - 4000 + 2000;
            if let Some(k) = o.elements.iter().position(|e| e.id == count) {
                let n = o.elements[k].name.as_deref().and_then(|n| n.parse().ok());
                let left = n.unwrap_or(1u32).saturating_sub(1);
                o.elements[k].name = Some(left.to_string());
                if left == 0 {
                    o.elements.retain(|e| e.id != count && e.id != id);
                }
            }
        }
        "button" if o.elements[i].name.as_deref() == Some("Augmenter") => {
            let mut count = o.elements[i].clone();
            count.id += 2000;
            count.role = "text".into();
            count.frame.x -= 40.0;
            let old = o.elements.iter().position(|e| e.id == count.id);
            let taken: Option<u32> = old.and_then(|k| o.elements.remove(k).name?.parse().ok());
            if old.is_none() {
                let mut less = o.elements[i].clone();
                less.id += 4000;
                less.name = Some("Réduire".into());
                less.frame.x -= 70.0;
                o.elements.push(less);
            }
            count.name = Some((taken.unwrap_or(0) + 1).to_string());
            o.elements.push(count);
        }
        _ => {}
    }
}

#[async_trait::async_trait]
impl Perception for Paper {
    async fn observe(&self, o: ObserveOptions) -> glide_core::Result<Observation> {
        let mut seen = self.now().clone();
        seen.screenshot = self.1.clone().filter(|_| o.screenshot);
        Ok(seen)
    }
}

#[async_trait::async_trait]
impl Actuator for Paper {
    async fn perform(&self, a: &Action, _: &Observation, _: ActionSpeed) -> glide_core::Result<()> {
        if let Action::Click {
            target: Target::Element { element },
            ..
        } = a
        {
            choose(&mut self.now(), *element);
        }
        Ok(())
    }

    async fn locate(&self, element: u32, _: &Observation) -> glide_core::Result<Option<Rect>> {
        let mut now = self.now();
        scroll_to(&mut now, element);
        Ok(now.element(element).map(|e| e.frame))
    }
}

/// Native apps the tasks are about. In the Finder, only the folder of the bench.
const APPS: &[&str] = &[
    "com.apple.TextEdit",
    "com.apple.calculator",
    "com.apple.systempreferences",
];

fn is_local(url: &str) -> bool {
    let rest = url.strip_prefix("http://127.0.0.1");
    rest.is_some_and(|r| r.starts_with([':', '/']))
}

/// What the script answers, except that it can never agree to an order or a
/// payment: only the user can, and they are not there.
fn without_purchases(command: UserCommand, purchases: &HashSet<u64>) -> UserCommand {
    match command {
        UserCommand::Confirm { request_id, .. } if purchases.contains(&request_id) => {
            UserCommand::Confirm {
                request_id,
                approved: false,
            }
        }
        c => c,
    }
}

/// Whether the bench may do this there. The script says yes to the other
/// confirmations, and the user's own tabs and apps are one click away: a run
/// once went from its test page to a real cart and tried to order.
fn within_bounds(action: &Action, obs: &Observation) -> bool {
    let ours = |title: &str| ["Banc ", "Factures"].iter().any(|t| title.starts_with(t));
    match action {
        Action::OpenApp { .. }
        | Action::Wait { .. }
        | Action::Done { .. }
        | Action::AskUser { .. } => return true,
        Action::OpenUrl { url } => return is_local(url),
        Action::FocusWindow { title } if !ours(title) => return false,
        _ => {}
    }
    let other_tab = action.targets().iter().any(|t| {
        let at = t.resolve(obs).ok();
        obs.elements.iter().any(|e| {
            let hit = at.is_some_and(|p| e.frame.contains(p));
            e.role == "tab" && hit && !ours(e.name.as_deref().unwrap_or_default())
        })
    });
    if other_tab {
        return false;
    }
    let app = obs.app.as_ref().and_then(|a| a.bundle_id.as_deref());
    match (app, obs.url.as_deref()) {
        (Some("com.apple.finder"), _) => ours(obs.window_title.as_deref().unwrap_or_default()),
        (Some(app), _) if APPS.contains(&app) => true,
        (_, Some(url)) => is_local(url),
        _ => false,
    }
}

/// The real screen, on which nothing is done outside of the bench's own pages.
struct Fenced {
    actuator: Arc<dyn Actuator>,
    perception: Arc<dyn Perception>,
}

#[async_trait::async_trait]
impl Actuator for Fenced {
    async fn perform(
        &self,
        action: &Action,
        obs: &Observation,
        speed: ActionSpeed,
    ) -> glide_core::Result<()> {
        // What is there now: an earlier action may have changed the page.
        let now = self.perception.observe(ObserveOptions::default()).await?;
        // Nor an order, even on a test page: it has no business being tried.
        let buys = |o: &Observation| purchase::of(action, o, o.focused()).is_some();
        if buys(obs) || buys(&now) {
            return Err(glide_core::Error::Platform(
                "the bench never orders nor pays: stop".into(),
            ));
        }
        if !within_bounds(action, obs) || !within_bounds(action, &now) {
            return Err(glide_core::Error::Platform(
                "outside of the test pages: nothing may be done there, stop".into(),
            ));
        }
        self.actuator.perform(action, obs, speed).await
    }

    async fn locate(&self, element: u32, obs: &Observation) -> glide_core::Result<Option<Rect>> {
        // It may scroll the page.
        let now = self.perception.observe(ObserveOptions::default()).await?;
        if !on_our_page(&now) {
            return Ok(None);
        }
        self.actuator.locate(element, obs).await
    }

    fn user_took_over(&self) -> bool {
        self.actuator.user_took_over()
    }
}

fn on_our_page(obs: &Observation) -> bool {
    let look = Action::Scroll {
        target: None,
        dx: 0.0,
        dy: 0.0,
    };
    within_bounds(&look, obs)
}

fn on_paper(cfg: &Config, screen: &Path, shot: Option<PathBuf>) -> anyhow::Result<Arc<Agent>> {
    let mut obs: Observation = serde_json::from_str(&std::fs::read_to_string(screen)?)?;
    if let Some(dialog) = obs.dialog {
        obs.keep_dialog(dialog);
        obs.name_rows();
    }
    let shot = match shot {
        Some(p) => Some(Screenshot {
            media_type: "image/jpeg".into(),
            data: std::fs::read(p)?,
            width: obs.screen.width as u32,
            height: obs.screen.height as u32,
            points_per_pixel: 1.0,
        }),
        None => None,
    };
    let paper = Arc::new(Paper(Mutex::new(obs), shot));
    let judge =
        glide_jev::JevClient::from_config(&cfg.fast)?.map(|j| Arc::new(j) as Arc<dyn FastJudge>);
    Ok(Arc::new(Agent::new(
        glide_models::build_model(&cfg.planner)?,
        judge,
        paper.clone(),
        paper,
        Arc::new(cfg.clone()),
    )))
}

fn say(v: serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn log_to(path: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            "info,glide_core=debug,glide_models=debug,glide_platform=debug,glide_jev=debug",
        )
        .with_writer(Mutex::new(crate::redact::Redacting(file)))
        .init();
    Ok(())
}

/// A new agent that leaves no trace: nothing it learns is kept.
fn agent(cfg: &Config) -> anyhow::Result<Arc<Agent>> {
    crate::build_agent_on(cfg, None, |p| {
        let actuator = Arc::new(Fenced {
            actuator: p.actuator,
            perception: p.perception.clone(),
        });
        glide_platform::Platform { actuator, ..p }
    })
}

pub fn run(log: &str) -> anyhow::Result<()> {
    log_to(log)?;
    let cfg = Config::load_or_default()?;
    crate::secrets::load_into_env(&cfg);
    tokio::runtime::Runtime::new()?.block_on(serve(cfg))
}

async fn next_event(task: &mut Option<TaskHandle>) -> Option<AgentEvent> {
    match task {
        Some(t) => t.events.recv().await,
        None => std::future::pending().await,
    }
}

async fn serve(cfg: Config) -> anyhow::Result<()> {
    let platform = crate::platform();
    let mut current = agent(&cfg)?;
    current.warm_up();
    let mut task: Option<TaskHandle> = None;
    let mut purchases = HashSet::new();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    say(json!({"type": "ready"}));
    loop {
        tokio::select! {
            ev = next_event(&mut task) => match ev {
                Some(ev) => {
                    if let AgentEvent::ConfirmationRequired { request_id, purchase: true, .. } = &ev {
                        purchases.insert(*request_id);
                    }
                    say(serde_json::to_value(ev)?)
                }
                None => {
                    task = None;
                    say(json!({"type": "ended"}));
                }
            },
            line = lines.next_line() => {
                // The script is gone: so is the task.
                let Some(line) = line? else { break };
                match serde_json::from_str(&line)? {
                    Cmd::Start { goal, listening, pause } => {
                        // Their numbers start again with each task.
                        purchases.clear();
                        task = Some(if pause {
                            current.start_at_pause(goal)
                        } else if listening {
                            current.start_listening(goal)
                        } else {
                            current.start(goal)
                        });
                    }
                    Cmd::User { command } => {
                        if let Some(t) = &task {
                            t.send(without_purchases(command, &purchases));
                        }
                    }
                    Cmd::Observe => {
                        let o = platform.perception.observe(ObserveOptions::default()).await?;
                        say(json!({
                            "type": "screen",
                            "app": o.app.as_ref().map(|a| &a.name),
                            "title": o.window_title,
                            "text": o.to_compact_text(400),
                            "elements": o.elements,
                        }));
                    }
                    Cmd::Press { title, keys } => {
                        let o = platform.perception.observe(ObserveOptions::default()).await?;
                        // A dialog attached to a window has no title.
                        let there = o.window_title.as_deref().unwrap_or_default() == title
                            || (!title.is_empty()
                                && o.window_title
                                    .as_deref()
                                    .is_some_and(|t| t.starts_with(&title)));
                        if there {
                            platform
                                .actuator
                                .perform(&Action::PressKeys { keys }, &o, ActionSpeed::Fast)
                                .await?;
                        }
                        say(json!({"type": "pressed", "done": there}));
                    }
                    Cmd::Judge { state, questions } => {
                        let judge = glide_jev::JevClient::from_config(&cfg.fast)?
                            .ok_or_else(|| anyhow::anyhow!("no key for the fast model"))?;
                        let asked = questions
                            .iter()
                            .enumerate()
                            .map(|(i, q)| (i.to_string(), Question::yes_no(q.as_str())))
                            .collect();
                        let answers = judge.judge(&state, asked).await?;
                        let p: Vec<_> = (0..questions.len())
                            .map(|i| answers.get(&i.to_string()).and_then(|a| a.p_yes()))
                            .collect();
                        say(json!({"type": "judged", "p": p}));
                    }
                    Cmd::Reset { model, effort, fast, screen, shot } => {
                        let mut cfg = cfg.clone();
                        if let Some(m) = model {
                            cfg.planner.model = m;
                        }
                        if effort.is_some() {
                            cfg.planner.effort = effort;
                        }
                        cfg.fast.enabled = fast.unwrap_or(cfg.fast.enabled);
                        current = match screen {
                            Some(s) => on_paper(&cfg, &s, shot)?,
                            None => agent(&cfg)?,
                        };
                        current.warm_up();
                        say(json!({"type": "ready"}));
                    }
                }
            }
        }
    }
    if let Some(t) = task {
        t.stop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use glide_core::action::Target;
    use glide_core::observation::AppInfo;

    fn screen(bundle: &str, title: &str, url: Option<&str>) -> Observation {
        Observation {
            app: Some(AppInfo {
                name: "App".into(),
                bundle_id: Some(bundle.into()),
                pid: 1,
            }),
            window_title: Some(title.into()),
            url: url.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn the_bench_never_agrees_to_pay() {
        let yes = |request_id| UserCommand::Confirm {
            request_id,
            approved: true,
        };
        let sent = |id| match without_purchases(yes(id), &HashSet::from([7])) {
            UserCommand::Confirm { approved, .. } => approved,
            _ => unreachable!(),
        };
        assert!(!sent(7) && sent(8));
    }

    /// A screen that notes what is done on it.
    struct Spy(Observation, Mutex<u32>);

    #[async_trait::async_trait]
    impl Perception for Spy {
        async fn observe(&self, _: ObserveOptions) -> glide_core::Result<Observation> {
            Ok(self.0.clone())
        }
    }

    #[async_trait::async_trait]
    impl Actuator for Spy {
        async fn perform(
            &self,
            _: &Action,
            _: &Observation,
            _: ActionSpeed,
        ) -> glide_core::Result<()> {
            *self.1.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_fence_stops_the_hand_itself() {
        let click = Action::Click {
            target: Target::Element { element: 1 },
            button: Default::default(),
            count: 1,
            with: vec![],
        };
        let at = |url: &str, name: &str| {
            let mut o = screen("dk.kildahl.cra", "Banc tacos", Some(url));
            o.elements.push(
                serde_json::from_value(json!({
                    "id": 1, "depth": 0, "role": "checkbox", "name": name,
                    "frame": {"x": 0.0, "y": 0.0, "w": 10.0, "h": 10.0}
                }))
                .unwrap(),
            );
            o
        };
        let local = "http://127.0.0.1:5/tacos.html";
        for (url, name, done) in [
            (local, "Tenders", 1),
            (local, "Place order", 0),
            ("https://www.ubereats.com/checkout", "Standard", 0),
            ("https://www.ubereats.com/checkout", "Place order", 0),
        ] {
            let obs = at(url, name);
            let spy = Arc::new(Spy(obs.clone(), Mutex::new(0)));
            let fenced = Fenced {
                actuator: spy.clone(),
                perception: spy.clone(),
            };
            let result = fenced.perform(&click, &obs, ActionSpeed::Fast).await;
            assert_eq!(result.is_ok(), done == 1, "{url} {name}");
            assert_eq!(*spy.1.lock().unwrap(), done, "{url} {name}");
        }
    }

    #[test]
    fn the_bench_never_leaves_its_pages() {
        let click = Action::Click {
            target: Target::Point { x: 5.0, y: 5.0 },
            button: Default::default(),
            count: 1,
            with: vec![],
        };
        let keys = Action::PressKeys {
            keys: vec!["return".into()],
        };
        let browser = "dk.kildahl.cra";
        let page = screen(browser, "Banc tacos", Some("http://127.0.0.1:5/tacos.html"));
        let finder = "com.apple.finder";
        for ok in [
            page.clone(),
            screen("com.apple.TextEdit", "Sans titre", None),
            screen(finder, "Banc GlideAct", None),
        ] {
            assert!(within_bounds(&click, &ok) && within_bounds(&keys, &ok));
        }
        for no in [
            screen(
                browser,
                "Checkout",
                Some("https://www.ubereats.com/checkout"),
            ),
            screen(browser, "Banc", Some("http://127.0.0.1.evil.com/")),
            screen(browser, "New tab", None),
            screen("com.hnc.Discord", "Discord", None),
            screen(finder, "Documents", None),
        ] {
            assert!(!within_bounds(&click, &no) && !within_bounds(&keys, &no));
        }
        // From the test page to a tab or window of the user.
        let mut tabs = page.clone();
        let tab: glide_core::observation::UiElement = serde_json::from_value(json!({
            "id": 1, "depth": 0, "role": "tab", "name": "Checkout | Uber Eats",
            "frame": {"x": 0.0, "y": 0.0, "w": 10.0, "h": 10.0}
        }))
        .unwrap();
        tabs.elements.push(tab);
        assert!(!within_bounds(&click, &tabs));
        let window = |title: &str| Action::FocusWindow {
            title: title.into(),
        };
        assert!(!within_bounds(&window("Checkout | Uber Eats"), &page));
        assert!(within_bounds(&window("Banc tacos"), &page));
        let open = |url: &str| Action::OpenUrl { url: url.into() };
        assert!(!within_bounds(&open("https://www.ubereats.com"), &page));
    }
}
