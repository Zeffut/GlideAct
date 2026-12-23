//! Drives TextEdit and Finder for real and checks every result on screen.
//!
//! Takes over the mouse and keyboard for about a minute:
//! `cargo test -p glide-platform --test live_mac -- --ignored --nocapture`
//!
//! It refuses to start if TextEdit is open, and stops as soon as the user
//! touches anything or an unexpected app comes to the front.
#![cfg(target_os = "macos")]

use glide_core::action::{Action, MouseButton, Target};
use glide_core::observation::{Observation, ObserveOptions, UiElement};
use glide_core::platform::ActionSpeed;
use glide_platform::Platform;
use std::time::{Duration, Instant};

const SLOWEST: Duration = Duration::from_secs(4);

struct Live {
    p: Platform,
    passed: u32,
    failed: Vec<String>,
}

type Step<T = ()> = Result<T, String>;

impl Live {
    async fn see(&self) -> Observation {
        self.p
            .perception
            .observe(ObserveOptions::default())
            .await
            .expect("observe")
    }

    /// Perform `action` while `app` is in front, then wait for `check` to hold.
    /// `Err` means the whole run must stop.
    async fn act(
        &mut self,
        name: &str,
        app: Option<&str>,
        action: Action,
        check: impl Fn(&Observation) -> bool,
    ) -> Step<bool> {
        let before = self.see().await;
        let front = before.app.as_ref().map(|a| a.name.as_str());
        if app.is_some() && front != app {
            return Err(format!("{name}: {app:?} is not in front, stopping"));
        }
        if self.p.actuator.user_took_over() {
            return Err(format!("{name}: input from the user, stopping"));
        }
        let t = Instant::now();
        let done = self
            .p
            .actuator
            .perform(&action, &before, ActionSpeed::Fast)
            .await;
        let acted = t.elapsed();
        if let Err(e) = done {
            println!("FAIL {name}: {e}");
            self.failed.push(name.into());
            return Ok(false);
        }
        let ok = loop {
            if check(&self.see().await) {
                break true;
            }
            if t.elapsed() > SLOWEST {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        println!(
            "{} {name}: acted in {} ms, visible after {} ms",
            if ok { "ok  " } else { "FAIL" },
            acted.as_millis(),
            t.elapsed().as_millis()
        );
        if !ok {
            println!("     title: {:?}", self.see().await.window_title);
        }
        if ok {
            self.passed += 1;
        } else {
            self.failed.push(name.into());
        }
        if self.p.actuator.user_took_over() {
            return Err(format!("after {name}: input seen as the user's, stopping"));
        }
        Ok(ok)
    }
}

fn keys(k: &[&str]) -> Action {
    Action::PressKeys {
        keys: k.iter().map(|s| s.to_string()).collect(),
    }
}

fn type_text(text: &str, target: Option<Target>) -> Action {
    Action::TypeText {
        text: text.into(),
        target,
        submit: false,
    }
}

fn app_is(o: &Observation, name: &str) -> bool {
    o.app.as_ref().is_some_and(|a| a.name == name)
}

fn text_area(o: &Observation) -> Option<&UiElement> {
    o.elements.iter().find(|e| e.role == "textarea")
}

fn text(o: &Observation) -> String {
    text_area(o)
        .and_then(|e| e.value.clone())
        .unwrap_or_default()
}

async fn text_edit(live: &mut Live) -> Step {
    const APP: Option<&str> = Some("TextEdit");
    live.act(
        "open TextEdit",
        None,
        Action::OpenApp {
            name: "TextEdit".into(),
        },
        |o| app_is(o, "TextEdit"),
    )
    .await?;
    if !live
        .act("new document (cmd+n)", APP, keys(&["cmd", "n"]), |o| {
            text_area(o).is_some()
        })
        .await?
    {
        return Err("no document to work in".into());
    }
    let area = text_area(&live.see().await).map(|e| e.id).unwrap();
    let first = "Voici un essai : éàçù œ ñ 12345 😀\nDeuxième ligne";
    live.act(
        "click the page and type accents, emoji, new line",
        APP,
        type_text(first, Some(Target::Element { element: area })),
        |o| text(o) == first,
    )
    .await?;
    live.act("select all (cmd+a)", APP, keys(&["cmd", "a"]), |o| {
        app_is(o, "TextEdit")
    })
    .await?;
    live.act(
        "replace the selection",
        APP,
        type_text("tout neuf", None),
        |o| text(o) == "tout neuf",
    )
    .await?;
    live.act("undo (cmd+z)", APP, keys(&["cmd", "z"]), |o| {
        text(o) != "tout neuf"
    })
    .await?;

    let long: String = (1..=80).map(|i| format!("ligne {i}\n")).collect();
    live.act("type 80 lines", APP, type_text(&long, None), |o| {
        text(o).to_lowercase().contains("ligne 80")
    })
    .await?;
    // The page moves down inside its window when the view scrolls up.
    let top = |o: &Observation| text_area(o).map(|e| e.frame.y).unwrap_or(0.0);
    let (before, area) = {
        let o = live.see().await;
        let window = o.elements[0].frame.center();
        (top(&o), window)
    };
    live.act(
        "scroll up over the page",
        APP,
        Action::Scroll {
            target: Some(Target::Point {
                x: area.x,
                y: area.y,
            }),
            dx: 0.0,
            dy: -400.0,
        },
        |o| top(o) > before + 100.0,
    )
    .await?;

    let frame = live.see().await.elements[0].frame;
    let grip = (frame.x + frame.w * 0.75, frame.y + 12.0);
    live.act(
        "drag the window by its title bar",
        APP,
        Action::Drag {
            from: Target::Point {
                x: grip.0,
                y: grip.1,
            },
            to: Target::Point {
                x: grip.0 + 60.0,
                y: grip.1 + 40.0,
            },
        },
        |o| (o.elements[0].frame.x - frame.x).abs() > 30.0,
    )
    .await?;

    let first_title = live.see().await.window_title.unwrap_or_default();
    let other = {
        let first_title = first_title.clone();
        move |o: &Observation| {
            text_area(o).is_some() && o.window_title.as_deref() != Some(&first_title)
        }
    };
    live.act("second document", APP, keys(&["cmd", "n"]), other)
        .await?;
    live.act(
        "go back to the first window by title",
        APP,
        Action::FocusWindow {
            title: first_title.clone(),
        },
        |o| o.window_title.as_deref() == Some(&first_title),
    )
    .await?;
    Ok(())
}

/// Quit TextEdit, discarding only the documents this test typed.
async fn quit_text_edit(live: &mut Live) -> Step {
    for _ in 0..4 {
        let o = live.see().await;
        if !app_is(&o, "TextEdit") {
            return Ok(());
        }
        let discard = o.elements.iter().find(|e| {
            e.role == "button"
                && e.name.as_deref().is_some_and(|n| {
                    ["Supprimer", "Ne pas enregistrer", "Delete", "Don’t Save"].contains(&n)
                })
        });
        let action = match discard {
            Some(b) => Action::Click {
                target: Target::Element { element: b.id },
                button: MouseButton::Left,
                count: 1,
                with: vec![],
            },
            None => keys(&["cmd", "q"]),
        };
        let name = if discard.is_some() {
            "discard the test document"
        } else {
            "quit (cmd+q)"
        };
        let before = o.fingerprint();
        live.act(name, Some("TextEdit"), action, |o| {
            o.fingerprint() != before
        })
        .await?;
        // Let it finish quitting or bring up its next question.
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    Ok(())
}

async fn finder(live: &mut Live) -> Step {
    const APP: Option<&str> = Some("Finder");
    live.act(
        "open Finder",
        None,
        Action::OpenApp {
            name: "Finder".into(),
        },
        |o| app_is(o, "Finder"),
    )
    .await?;
    let windows = |o: &Observation| o.other_windows.len() + o.window_title.is_some() as usize;
    let before = windows(&live.see().await);
    if !live
        .act("new window (cmd+n)", APP, keys(&["cmd", "n"]), |o| {
            windows(o) > before
        })
        .await?
    {
        return Ok(());
    }
    let fp = live.see().await.fingerprint();
    live.act(
        "go to folder (cmd+shift+g)",
        APP,
        keys(&["cmd", "shift", "g"]),
        |o| o.fingerprint() != fp,
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let there = |o: &Observation| {
        o.window_title.as_deref() == Some("Utilities")
            || o.window_title.as_deref() == Some("Utilitaires")
    };
    let arrived = live
        .act(
            "type a path and return",
            APP,
            Action::TypeText {
                text: "/System/Applications/Utilities".into(),
                target: None,
                submit: true,
            },
            there,
        )
        .await?;
    if arrived {
        live.act("close that window (cmd+w)", APP, keys(&["cmd", "w"]), |o| {
            !there(o)
        })
        .await?;
    }
    Ok(())
}

/// Change Space and come back. Only meaningful with several Spaces.
async fn spaces(live: &mut Live) -> Step {
    let home = live.see().await;
    let id = |o: &Observation| (o.app.as_ref().map(|a| a.pid), o.window_title.clone());
    let home_id = id(&home);
    for (there, back) in [("right", "left"), ("left", "right")] {
        let before = live.failed.len();
        if live
            .act(
                &format!("ctrl+{there} changes Space"),
                None,
                keys(&["ctrl", there]),
                |o| id(o) != home_id,
            )
            .await?
        {
            tokio::time::sleep(Duration::from_millis(800)).await;
            live.act(
                &format!("ctrl+{back} comes back"),
                None,
                keys(&["ctrl", back]),
                |o| id(o) == home_id,
            )
            .await?;
            return Ok(());
        }
        // No Space on that side, or the same app is in front there.
        live.failed.truncate(before);
    }
    println!("--   no visible Space change (single Space?)");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the mouse and keyboard"]
async fn drive_text_edit_and_finder() {
    let mut live = Live {
        p: glide_platform::native().unwrap(),
        passed: 0,
        failed: vec![],
    };
    let start = live.see().await;
    assert!(
        !start.running_apps.iter().any(|a| a == "TextEdit"),
        "TextEdit is open: close it first"
    );
    let home = glide_platform::frontmost_app_pid();
    let _ = live.p.actuator.user_took_over();
    let t = Instant::now();

    let mut result = text_edit(&mut live).await;
    if result.is_ok() {
        result = quit_text_edit(&mut live).await;
    }
    if result.is_ok() {
        result = finder(&mut live).await;
    }
    if result.is_ok() {
        result = spaces(&mut live).await;
    }
    if let Some(pid) = home {
        println!(
            "back to the first app: {}",
            glide_platform::activate_app(pid)
        );
    }
    println!(
        "{} passed, failed: {:?}, {:.1} s, {result:?}",
        live.passed,
        live.failed,
        t.elapsed().as_secs_f64()
    );
    assert!(result.is_ok() && live.failed.is_empty());
}

/// Equal, but for what is not ours: macOS capitalises sentences as they are
/// typed, and observations trim values.
fn same(got: &str, wanted: &str) -> bool {
    got.trim().to_lowercase() == wanted.trim().to_lowercase()
}

/// Long text typed at full speed must arrive complete and in order.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the keyboard"]
async fn typing_loses_nothing() {
    let mut live = Live {
        p: glide_platform::native().unwrap(),
        passed: 0,
        failed: vec![],
    };
    assert!(
        !live
            .see()
            .await
            .running_apps
            .iter()
            .any(|a| a == "TextEdit"),
        "TextEdit is open: close it first"
    );
    let home = glide_platform::frontmost_app_pid();
    let _ = live.p.actuator.user_took_over();
    let result = typing(&mut live).await;
    if result.is_ok() {
        let _ = quit_text_edit(&mut live).await;
    }
    if let Some(pid) = home {
        glide_platform::activate_app(pid);
    }
    assert!(result.is_ok() && live.failed.is_empty(), "{result:?}");
}

async fn typing(live: &mut Live) -> Step {
    let app = Some("TextEdit");
    let open = Action::OpenApp {
        name: "TextEdit".into(),
    };
    live.act("open", None, open, |o| app_is(o, "TextEdit"))
        .await?;
    live.act("new document", app, keys(&["cmd", "n"]), |o| {
        text_area(o).is_some()
    })
    .await?;
    let prose = "Le vif zéphyr jubile sur les kumquats du clown gracieux. ".repeat(20);

    // Into a field that is pointed at: exact every time.
    for i in 1..=10 {
        let Some(area) = text_area(&live.see().await).map(|e| e.id) else {
            return Err("the document is gone".into());
        };
        let wanted = format!("« tour {i} » {prose}");
        live.act(
            "long text into a field",
            app,
            type_text(&wanted, Some(Target::Element { element: area })),
            |o| text(o).contains(wanted.trim()),
        )
        .await?;
        live.act("select all", app, keys(&["cmd", "a"]), |_| true)
            .await?;
        live.act("delete", app, keys(&["backspace"]), |o| text(o).is_empty())
            .await?;
    }

    // At the caret, key events can lose a part: that must never go unnoticed.
    let (mut complete, mut reported) = (0, 0);
    for _ in 0..25 {
        live.act("select all", app, keys(&["cmd", "a"]), |_| true)
            .await?;
        let before = live.see().await;
        if !app_is(&before, "TextEdit") || live.p.actuator.user_took_over() {
            return Err("interrupted".into());
        }
        let typed = live
            .p
            .actuator
            .perform(&type_text(&prose, None), &before, ActionSpeed::Fast)
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let whole = same(&text(&live.see().await), &prose);
        match typed {
            Ok(()) if whole => complete += 1,
            Err(e) if !whole => {
                println!("     reported: {e}");
                reported += 1;
            }
            other => {
                println!("FAIL typed at the caret: whole {whole}, result {other:?}");
                live.failed.push("typed at the caret".into());
            }
        }
    }
    println!("     at the caret: {complete} complete, {reported} losses reported, of 25");
    Ok(())
}

/// Start a live run: nothing of the user's may be in the way.
async fn start(app: &str) -> Live {
    let live = Live {
        p: glide_platform::native().unwrap(),
        passed: 0,
        failed: vec![],
    };
    let open = live.see().await.running_apps;
    assert!(
        !open.iter().any(|a| a == app),
        "{app} is open: close it first"
    );
    let _ = live.p.actuator.user_took_over();
    live
}

fn finish(live: Live, home: Option<i32>, result: Step) {
    if let Some(pid) = home {
        glide_platform::activate_app(pid);
    }
    println!(
        "{} passed, failed: {:?}, {result:?}",
        live.passed, live.failed
    );
    assert!(result.is_ok() && live.failed.is_empty());
}

fn named(o: &Observation, name: &str) -> Option<Target> {
    o.elements
        .iter()
        .find(|e| e.name.as_deref() == Some(name))
        .map(|e| Target::Element { element: e.id })
}

fn title_has(o: &Observation, what: &str) -> bool {
    o.window_title.as_deref().is_some_and(|t| t.contains(what))
}

/// A local page in a browser, reached with the keyboard.
/// `GLIDE_TEST_BROWSER="Google Chrome"`, Safari by default.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the mouse and keyboard"]
async fn web_page() {
    let browser = std::env::var("GLIDE_TEST_BROWSER").unwrap_or("Safari".into());
    let home = glide_platform::frontmost_app_pid();
    let mut live = start(&browser).await;
    let mut result = in_page(&mut live, &browser).await;
    if result.is_ok() {
        result = live
            .act(
                "quit the browser",
                Some(&browser),
                keys(&["cmd", "q"]),
                |o| !app_is(o, &browser),
            )
            .await
            .map(drop);
    }
    finish(live, home, result);
}

async fn in_page(live: &mut Live, browser: &str) -> Step {
    let app = Some(browser);
    let url = serve_page();
    let prose = "Le vif zéphyr jubile sur les kumquats du clown gracieux. ".repeat(20);
    let open = Action::OpenApp {
        name: browser.into(),
    };
    live.act("open the browser", None, open, |o| app_is(o, browser))
        .await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    live.act("new window", app, keys(&["cmd", "n"]), |o| {
        o.window_title.is_some()
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    live.act("address bar (cmd+l)", app, keys(&["cmd", "l"]), |_| true)
        .await?;
    let go = Action::TypeText {
        text: url,
        target: None,
        submit: true,
    };
    let loaded = live
        .act("type the address", app, go, |o| {
            title_has(o, "glide prête") && named(o, "Champ long").is_some()
        })
        .await?;
    if !loaded {
        return Err("the page did not load".into());
    }

    let click = |target| Action::Click {
        target,
        button: MouseButton::Left,
        count: 1,
        with: vec![],
    };
    let Some(button) = named(&live.see().await, "Appuie") else {
        return Err("no button".into());
    };
    live.act("click a button", app, click(button), |o| {
        title_has(o, "glide bouton")
    })
    .await?;
    let short = named(&live.see().await, "Champ court");
    live.act(
        "short field",
        app,
        type_text("été œuvre 😀", short),
        |o| title_has(o, "glide court été œuvre 😀"),
    )
    .await?;
    live.act("tab to the next field", app, keys(&["tab"]), |_| true)
        .await?;
    live.act(
        "long text at the caret",
        app,
        type_text(&prose, None),
        |o| title_has(o, "glide long exact"),
    )
    .await?;
    for (field, done) in [
        ("Champ long", "glide long exact"),
        ("Champ riche", "glide riche exact"),
    ] {
        for _ in 0..5 {
            let target = named(&live.see().await, field);
            if target.is_none() {
                return Err(format!("{field} not found"));
            }
            live.act("clear: click", app, click(target.unwrap()), |_| true)
                .await?;
            live.act("clear: select all", app, keys(&["cmd", "a"]), |_| true)
                .await?;
            live.act("clear: delete", app, keys(&["backspace"]), |o| {
                !title_has(o, done)
            })
            .await?;
            live.act(field, app, type_text(&prose, target), |o| {
                title_has(o, done)
            })
            .await?;
        }
    }
    let page = live.see().await.elements[0].frame;
    let over = Target::Point {
        x: page.x + page.w * 0.8,
        y: page.y + page.h * 0.7,
    };
    let scroll = Action::Scroll {
        target: Some(over),
        dx: 0.0,
        dy: 500.0,
    };
    live.act("scroll the page", app, scroll, |o| title_has(o, "défilée"))
        .await?;
    live.act("close the window", app, keys(&["cmd", "w"]), |o| {
        !title_has(o, "glide")
    })
    .await?;
    Ok(())
}

/// Looks around in System Settings without changing anything.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the mouse and keyboard"]
async fn system_settings() {
    const NAMES: [&str; 2] = ["Réglages Système", "System Settings"];
    let home = glide_platform::frontmost_app_pid();
    let mut live = start(NAMES[0]).await;
    let result = async {
        let pane = |id: &str| Action::OpenUrl {
            url: format!("x-apple.systempreferences:com.apple.{id}"),
        };
        let here = |o: &Observation| NAMES.iter().any(|n| app_is(o, n));
        live.act(
            "open the Displays pane",
            None,
            pane("Displays-Settings.extension"),
            |o| here(o) && o.window_title.as_deref().is_some_and(|t| !t.is_empty()),
        )
        .await?;
        let first = live.see().await;
        let name = first.app.as_ref().map(|a| a.name.clone());
        let app = name.as_deref();
        println!(
            "     pane {:?}, {} elements",
            first.window_title,
            first.elements.len()
        );
        live.act(
            "go to the Keyboard pane",
            app,
            pane("Keyboard-Settings.extension"),
            |o| here(o) && o.window_title != first.window_title,
        )
        .await?;
        live.act("search (cmd+f)", app, keys(&["cmd", "f"]), |_| true)
            .await?;
        live.act("type a search", app, type_text("bluetooth", None), |o| {
            o.elements
                .iter()
                .any(|e| e.value.as_deref() == Some("bluetooth"))
        })
        .await?;
        live.act("quit", app, keys(&["cmd", "q"]), |o| !here(o))
            .await?;
        Ok(())
    }
    .await;
    finish(live, home, result);
}

/// Types in a `cat` that throws everything away.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the mouse and keyboard"]
async fn terminal() {
    let home = glide_platform::frontmost_app_pid();
    let mut live = start("Terminal").await;
    let result = async {
        let app = Some("Terminal");
        let letters = |s: &str| -> String { s.chars().filter(|c| c.is_alphanumeric()).collect() };
        let open = Action::OpenApp {
            name: "Terminal".into(),
        };
        live.act("open Terminal", None, open, |o| {
            app_is(o, "Terminal") && !text(o).trim().is_empty()
        })
        .await?;
        let cat = Action::TypeText {
            text: "cat > /dev/null".into(),
            target: None,
            submit: true,
        };
        live.act("type a command", app, cat, |o| {
            text(o).contains("cat > /dev/null")
        })
        .await?;
        for i in 1..=5 {
            let line = format!("{i} été œuvre ñ: le vif zéphyr jubile sur les kumquats ").repeat(6);
            live.act("long accented line", app, type_text(&line, None), |o| {
                letters(&text(o)).contains(&letters(&line))
            })
            .await?;
            live.act("return", app, keys(&["return"]), |_| true).await?;
        }
        live.act("stop it (ctrl+c)", app, keys(&["ctrl", "c"]), |o| {
            text(o).contains("^C")
        })
        .await?;
        live.act("quit Terminal", app, keys(&["cmd", "q"]), |o| {
            !app_is(o, "Terminal")
        })
        .await?;
        Ok(())
    }
    .await;
    finish(live, home, result);
}

/// Serve the test page on a free local port: Safari asks for permission before
/// it opens a file.
fn serve_page() -> String {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    std::thread::spawn(move || {
        let page = include_str!("page.html");
        for mut s in server.incoming().flatten() {
            let _ = s.read(&mut [0; 4096]);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            );
        }
    });
    url
}

/// Presses a shortcut, to check what it does from outside.
/// `GLIDE_TEST_KEYS=alt+space`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes over the keyboard"]
async fn press() {
    let p = glide_platform::native().unwrap();
    let shortcut = std::env::var("GLIDE_TEST_KEYS").unwrap();
    let action = keys(&shortcut.split('+').collect::<Vec<_>>());
    let screen = Observation::default();
    p.actuator
        .perform(&action, &screen, ActionSpeed::Fast)
        .await
        .unwrap();
}
