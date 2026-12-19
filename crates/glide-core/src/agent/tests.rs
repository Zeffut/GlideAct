use super::*;
use crate::action::Target;
use crate::judge::{Answer, Question};
use crate::model::{StopReason, Usage};
use crate::observation::tests::sample;
use crate::platform::ActionSpeed;
use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Planner that replays scripted turns and records the requests it got.
struct ScriptedPlanner {
    turns: Mutex<VecDeque<Vec<ModelEvent>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedPlanner {
    fn new(turns: Vec<Vec<ModelEvent>>) -> Arc<Self> {
        Arc::new(Self {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(vec![]),
        })
    }
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ModelEvent {
    ModelEvent::ToolCall {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn done_event() -> ModelEvent {
    ModelEvent::Done {
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
    }
}

#[async_trait]
impl LanguageModel for ScriptedPlanner {
    fn id(&self) -> &str {
        "test/scripted"
    }
    fn supports_vision(&self) -> bool {
        false
    }
    async fn stream(&self, req: ModelRequest) -> Result<BoxStream<'static, Result<ModelEvent>>> {
        self.requests.lock().unwrap().push(req);
        let turn = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("planner called more than scripted");
        Ok(Box::pin(stream::iter(turn.into_iter().map(Ok))))
    }
}

type AnswerFn = dyn Fn(&BTreeMap<String, Question>) -> BTreeMap<String, Answer> + Send + Sync;

struct FakeJudge {
    answers: Box<AnswerFn>,
    calls: AtomicUsize,
}

#[async_trait]
impl FastJudge for FakeJudge {
    async fn judge(
        &self,
        _state: &str,
        q: BTreeMap<String, Question>,
    ) -> Result<BTreeMap<String, Answer>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok((self.answers)(&q))
    }
}

#[derive(Default)]
struct FakeScreen {
    performed: Mutex<Vec<Action>>,
}

#[async_trait]
impl Perception for FakeScreen {
    async fn observe(&self, _o: ObserveOptions) -> Result<Observation> {
        let mut obs = sample();
        // Reflect how many actions ran so "screen unchanged" detection sees progress.
        obs.window_title = Some(format!("Inbox ({})", self.performed.lock().unwrap().len()));
        Ok(obs)
    }
}

#[async_trait]
impl Actuator for FakeScreen {
    async fn perform(&self, action: &Action, _obs: &Observation, _s: ActionSpeed) -> Result<()> {
        self.performed.lock().unwrap().push(action.clone());
        Ok(())
    }
}

fn agent(
    planner: Arc<ScriptedPlanner>,
    judge: Option<Arc<FakeJudge>>,
    screen: Arc<FakeScreen>,
) -> Arc<Agent> {
    let judge = judge.map(|j| j as Arc<dyn FastJudge>);
    Arc::new(Agent::new(
        planner,
        judge,
        screen.clone(),
        screen,
        Arc::new(Config::default()),
    ))
}

async fn collect(mut h: TaskHandle) -> Vec<AgentEvent> {
    let mut out = vec![];
    while let Some(e) = h.events.recv().await {
        out.push(e);
    }
    out
}

fn finished(events: &[AgentEvent]) -> Option<&str> {
    events.iter().find_map(|e| match e {
        AgentEvent::Finished { summary, .. } => Some(summary.as_str()),
        _ => None,
    })
}

#[tokio::test]
async fn planner_batch_then_done() {
    let planner = ScriptedPlanner::new(vec![
        vec![
            call(
                "a",
                "type_text",
                json!({"element": 4, "text": "bob@example.com"}),
            ),
            call("b", "press_keys", json!({"keys": ["tab"]})),
            done_event(),
        ],
        vec![
            call("c", "done", json!({"summary": "Destinataire ajouté."})),
            done_event(),
        ],
    ]);
    let screen = Arc::new(FakeScreen::default());
    let events =
        collect(agent(planner.clone(), None, screen.clone()).start("Mets bob en destinataire"))
            .await;

    assert_eq!(finished(&events), Some("Destinataire ajouté."));
    assert_eq!(screen.performed.lock().unwrap().len(), 2);

    // Second request carries both tool results first, then the new screen; the
    // first screen has been elided from history.
    let reqs = planner.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let msgs = &reqs[1].messages;
    assert_eq!(msgs.len(), 3);
    let first_user = &msgs[0].content;
    assert!(first_user
        .iter()
        .any(|p| matches!(p, ContentPart::Text { text } if text == "[earlier screen omitted]")));
    let last_user = &msgs[2].content;
    assert!(matches!(last_user[0], ContentPart::ToolResult { ref content, .. } if content == "ok"));
    assert!(matches!(last_user[1], ContentPart::ToolResult { .. }));
    assert!(
        matches!(last_user.last(), Some(ContentPart::Text { text }) if text.starts_with(SCREEN_MARKER))
    );
}

#[tokio::test]
async fn fast_path_skips_planner() {
    let planner = ScriptedPlanner::new(vec![]); // panics if called
    let judge = Arc::new(FakeJudge {
        answers: Box::new(|q| {
            let mut a = BTreeMap::new();
            assert!(
                q.contains_key("route")
                    && q.contains_key("element")
                    && q.contains_key("irreversible")
            );
            a.insert("irreversible".into(), Answer::YesNo { p_yes: 0.02 });
            a.insert(
                "route".into(),
                Answer::Choice {
                    key: "click".into(),
                    confidence: 0.97,
                },
            );
            a.insert(
                "element".into(),
                Answer::Choice {
                    key: "4".into(),
                    confidence: 0.93,
                },
            );
            a
        }),
        calls: AtomicUsize::new(0),
    });
    let screen = Arc::new(FakeScreen::default());
    let events =
        collect(agent(planner, Some(judge.clone()), screen.clone()).start("clique sur To")).await;

    assert!(finished(&events).is_some());
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Action {
            route: Route::FastPath,
            ..
        }
    )));
    let performed = screen.performed.lock().unwrap();
    assert_eq!(performed[0].targets(), vec![Target::Element { element: 4 }]);
    assert_eq!(
        judge.calls.load(Ordering::SeqCst),
        1,
        "routing, targeting and safety in one round-trip"
    );
}

#[tokio::test]
async fn low_confidence_falls_back_to_planner() {
    let planner = ScriptedPlanner::new(vec![vec![
        call("a", "done", json!({"summary": "ok"})),
        done_event(),
    ]]);
    let judge = Arc::new(FakeJudge {
        answers: Box::new(|_| {
            let mut a = BTreeMap::new();
            a.insert(
                "route".into(),
                Answer::Choice {
                    key: "plan".into(),
                    confidence: 0.99,
                },
            );
            a
        }),
        calls: AtomicUsize::new(0),
    });
    let screen = Arc::new(FakeScreen::default());
    let events = collect(agent(planner.clone(), Some(judge), screen).start("write an email")).await;
    assert_eq!(finished(&events), Some("ok"));
    assert_eq!(planner.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn irreversible_action_waits_for_confirmation() {
    let planner = ScriptedPlanner::new(vec![
        vec![
            call("a", "click", json!({"element": 2})), // "Send"
            call("b", "press_keys", json!({"keys": ["cmd", "w"]})),
            done_event(),
        ],
        vec![
            call("c", "done", json!({"summary": "Not sent."})),
            done_event(),
        ],
    ]);
    let screen = Arc::new(FakeScreen::default());
    let mut h = agent(planner.clone(), None, screen.clone()).start("send it");
    let mut events = vec![];
    while let Some(e) = h.events.recv().await {
        if let AgentEvent::ConfirmationRequired { request_id, .. } = &e {
            h.send(UserCommand::Confirm {
                request_id: *request_id,
                approved: false,
            });
        }
        events.push(e);
    }
    assert_eq!(finished(&events), Some("Not sent."));
    assert!(
        screen.performed.lock().unwrap().is_empty(),
        "declined click and the rest of the batch must not run"
    );
    let reqs = planner.requests.lock().unwrap();
    let last_user = &reqs[1].messages.last().unwrap().content;
    assert!(
        matches!(&last_user[0], ContentPart::ToolResult { content, is_error: true, .. } if content.contains("declined"))
    );
    assert!(
        matches!(&last_user[1], ContentPart::ToolResult { content, .. } if content.starts_with("not executed"))
    );
}

#[tokio::test]
async fn text_answer_finishes() {
    let planner = ScriptedPlanner::new(vec![vec![
        ModelEvent::TextDelta("Tu as 3 mails ".into()),
        ModelEvent::TextDelta("non lus.".into()),
        ModelEvent::Done {
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
        },
    ]]);
    let events =
        collect(agent(planner, None, Arc::new(FakeScreen::default())).start("combien de mails ?"))
            .await;
    assert_eq!(finished(&events), Some("Tu as 3 mails non lus."));
}

#[tokio::test]
async fn ask_user_then_continue() {
    let planner = ScriptedPlanner::new(vec![
        vec![
            call("a", "ask_user", json!({"question": "Quel Bob ?"})),
            done_event(),
        ],
        vec![call("b", "done", json!({"summary": "ok"})), done_event()],
    ]);
    let mut h = agent(planner.clone(), None, Arc::new(FakeScreen::default())).start("écris à Bob");
    let mut events = vec![];
    while let Some(e) = h.events.recv().await {
        if matches!(e, AgentEvent::Question { .. }) {
            h.send(UserCommand::Answer {
                text: "Bob Martin".into(),
            });
        }
        events.push(e);
    }
    assert_eq!(finished(&events), Some("ok"));
    let reqs = planner.requests.lock().unwrap();
    let last_user = &reqs[1].messages.last().unwrap().content;
    assert!(last_user.iter().any(
        |p| matches!(p, ContentPart::Text { text } if text.contains("User update: Bob Martin"))
    ));
}

#[tokio::test]
async fn stop_cancels() {
    let planner = ScriptedPlanner::new(vec![vec![
        call("a", "click", json!({"element": 2})),
        done_event(),
    ]]);
    let mut h = agent(planner, None, Arc::new(FakeScreen::default())).start("send");
    let mut events = vec![];
    while let Some(e) = h.events.recv().await {
        if matches!(e, AgentEvent::ConfirmationRequired { .. }) {
            h.send(UserCommand::Stop);
        }
        events.push(e);
    }
    assert!(matches!(events.last(), Some(AgentEvent::Stopped)));
}

#[test]
fn base64_matches_reference() {
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
}
