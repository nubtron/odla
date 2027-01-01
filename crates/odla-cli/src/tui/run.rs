//! The loop of the interface, and the waits that stand in for it: a build, signing in,
//! a question before the start.

use std::io::{Stdout, stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, poll, read};
use crossterm::{cursor, terminal};
use ratatui::style::{Color, Style};
use odla_core::agent::{Event, PromptKind};
use odla_core::message::Message;
use odla_core::mcp::Server;
use odla_core::dialog::WaitReason;
use odla_core::extension::{is_child, restart_others, startup_wait};
use odla_core::provider;
use odla_core::session::Session;
use odla_core::sys::Signals;
use tokio::sync::mpsc;

use crate::{Setup, open_page};

use super::{App, Before, Reload, SPIN, Start, approval, clipboard, dim, reload};
#[cfg(windows)]
use super::handover;
#[cfg(unix)]
use super::sleep;
use super::conversation::reply_markdown;
use super::printed::Item;
use super::screen::Screen;
use super::sleep::Seen;
use super::trust::{Answer, Question};
use super::raw::{Inputs, RawMode, read_inputs};

pub const FRAME: Duration = Duration::from_millis(33);
/// How long nothing has to happen before a restart that another odla asked for.
const QUIET: Duration = Duration::from_secs(1);

pub async fn run(mut setup: Setup, start: Start, prompt: Option<String>, draft: Option<String>, before: Before) -> anyhow::Result<()> {
    let mut raw = RawMode::enter()?;
    let mut screen = Screen::new(stdout());
    // Before the thread that reads inputs starts: it owns crossterm's reader
    // after that, and this asks the terminal itself. Where the cursor rests
    // says where mouse input in a dialog falls, see `Screen::draw`.
    if let Ok((_, row)) = cursor::position() {
        screen.resume_row(usize::from(row));
    }
    let mut signals = Signals::new()?;
    let asks = setup.unanswered() && !is_child();
    // Keys typed before the question can be seen are no answer to it.
    while asks && poll(Duration::ZERO)? {
        read()?;
    }
    let (mut inputs, reader) = read_inputs();
    let mut problem = None;
    if asks {
        match ask_first(&mut setup, &start, &mut screen, &mut inputs, &mut signals).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => problem = Some(error),
        }
    }
    let resized = matches!(before, Before::Asleep(_, true));
    let welcome = prompt.is_none() && draft.is_none();
    let mut app = begin(setup, start, before, welcome, problem, &mut screen).await?;
    if let Some(prompt) = prompt {
        app.send(PromptKind::Steering, prompt);
    }
    if let Some(draft) = draft {
        app.editor.set(&draft);
    }
    app.draw(&mut screen)?;
    if resized {
        sleep_again(&mut app, &raw, &mut screen, &mut inputs).await?;
    }
    let mut drawn = Instant::now();
    // When something last happened, or was going on.
    let mut active = drawn;
    let mut dirty = false;
    while !app.quit {
        let wait = if dirty { Some(FRAME) } else { app.working.map(|_| SPIN).or_else(|| app.moves()) };
        let next = wait.map(|wait| drawn + wait).into_iter().chain(app.reflow_at).chain(app.recent_at).chain(app.jobs_at).min();
        let sleep = app.setup.sleep_after.filter(|_| !dirty && app.can_sleep()).map(|after| active + after);
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Ok(input)) => app.input(input)?,
                // The terminal is gone.
                Some(Err(_)) | None => return Ok(()),
            },
            event = app.agent.next() => match event {
                Some(event) => {
                    // Names for the pane ids this reply mentions, gathered now, so showing it does not ask the workspace while drawing.
                    if let Event::Reply { message, .. } = &event
                        && let Message::Assistant(assistant) = message.as_ref()
                    {
                        let text = reply_markdown(assistant);
                        app.agent.pane_names(&odla_core::extension::pane_ids(&text)).await;
                    }
                    app.event(event)
                }
                None => anyhow::bail!("the agent stopped unexpectedly"),
            },
            () = until(next) => {
                app.draw(&mut screen)?;
                drawn = Instant::now();
                // All that happens is drawn, but so is an age that only gets older.
                if dirty || !app.can_sleep() {
                    active = drawn;
                }
                dirty = false;
                continue;
            }
            () = until(sleep) => app.sleepy = Some(false),
            () = tokio::time::sleep(QUIET), if app.restart.is_some() || app.reload.is_some() => {
                if app.reload.is_some() {
                    // Nobody is typing, so a draft can go along.
                    let ready = app.is_idle();
                    app.try_reload(ready);
                } else if !app.can_restart() {
                    continue;
                }
                if app.reload.is_none() && let Some((binary, asked)) = app.restart.take() {
                    match restart(raw, &mut app, &mut screen, &binary, asked).await? {
                        Some(still) => raw = still,
                        None => return handed_over(inputs, reader),
                    }
                }
            }
            _ = &mut signals.hangup => return Ok(()),
            _ = &mut signals.terminate => break,
        }
        if let Some(reload) = app.build.take() {
            match build(&mut app, reload, &mut screen, &mut inputs, &mut signals).await? {
                Waited::Gone => return Ok(()),
                Waited::Cancelled => {}
                Waited::Done(binary) => match restart(raw, &mut app, &mut screen, &binary, true).await? {
                    Some(still) => raw = still,
                    None => return handed_over(inputs, reader),
                },
            }
        }
        if let Some(asked) = app.sleepy.take()
            && let Err(error) = app.sleep(&raw, &mut screen, &mut inputs).await
            && asked
        {
            app.note(&format!("Not now: {error:#}."), Style::new().fg(Color::Yellow));
        }
        if std::mem::take(&mut app.paste_image) {
            match clipboard::image().await {
                Ok(Some(path)) => app.editor.paste(&format!("{} ", path.display())),
                Ok(None) => app.note("There is no image in the clipboard.", dim()),
                Err(error) => app.note(&format!("Could not get the clipboard's image: {error:#}"), Style::new().fg(Color::Red)),
            }
        }
        // Signing in waits until no work or `!` command runs: it takes the prompt.
        if !app.busy() && let Some(to) = app.login.take() {
            match sign_in(&mut app, &mut screen, &mut inputs, &mut signals, &to).await? {
                Waited::Gone => return Ok(()),
                Waited::Done(Ok(())) => app.note(&format!("Signed in to {}.", to.name()), dim()),
                Waited::Done(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
                Waited::Cancelled => app.note("Not signed in.", dim()),
            }
        }
        dirty = true;
    }
    let done = app.take_done();
    screen.draw(terminal::size()?, &done, &[])?;
    drop(raw);
    say_how_to_resume(&app);
    Ok(())
}

/// Ask whether to trust the project before the session starts. `false` is to exit instead.
async fn ask_first(setup: &mut Setup, start: &Start, screen: &mut Screen<Stdout>, inputs: &mut Inputs, signals: &mut Signals) -> anyhow::Result<bool> {
    let cwd = setup.cwd.clone();
    let session = match start { Start::Open(session, _) => Some(session.id.as_str()), _ => None };
    let pane = setup.shared.panes.as_ref().map(|panes| panes.workspace().current_pane().to_owned());
    startup_wait(&cwd, session, pane.as_deref(), WaitReason::Trust, async {
        tokio::select! {
            answered = ask(setup, screen, inputs) => answered,
            _ = &mut signals.hangup => Ok(false),
            _ = &mut signals.terminate => Ok(false),
        }
    }).await
}

/// The interface with the session of `start`, going on from what was `before`. Without that,
/// a new session greets the user, in full with `welcome`.
async fn begin(
    setup: Setup,
    start: Start,
    before: Before,
    welcome: bool,
    problem: Option<anyhow::Error>,
    screen: &mut Screen<Stdout>,
) -> anyhow::Result<App> {
    let mut app = App::new(setup)?;
    if let Some(error) = problem {
        app.note(&format!("{error:#}"), Style::new().fg(Color::Red));
    }
    // After a reload the terminal still has it, and an agent that another one started
    // has nobody to greet.
    if matches!((&start, &before), (Start::New, Before::Nothing)) && !is_child() {
        app.logo(welcome);
    }
    let by_other = matches!(before, Before::Reload(true));
    app.show_context(!matches!(before, Before::Asleep(..)), !by_other);
    // What is noted above is not the replay's. A process that replaces this one
    // in the same terminal, as a reload does, drops the replay and keeps these:
    // the terminal still has the history, printed by the process before it.
    let noted = app.done.len();
    match start {
        Start::New => {}
        Start::Open(session, history) => {
            // Names for the pane ids the replay mentions, gathered now, so showing them does not ask the workspace while drawing.
            let mut ids = Vec::new();
            for message in &history {
                if let Message::Assistant(assistant) = message {
                    ids.extend(odla_core::extension::pane_ids(&reply_markdown(assistant)));
                }
            }
            app.agent.pane_names(&ids).await;
            app.open(App::agent_config(&app.setup)?, *session, history);
        }
        Start::Pick(asked) => app.pick(asked)?,
    }
    match before {
        Before::Nothing => {}
        Before::Reload(by_other) => {
            app.done.drain(noted..);
            if !by_other {
                app.note("Reloaded Odla.", dim());
            }
            #[cfg(unix)]
            if let Some((build, quick)) = reload::without_ghost(&app.setup.cwd) {
                app.reload = Some(Reload { build, quick, all: false, force: false, by_model: false, only_ghost: true });
            }
        }
        Before::Asleep(Seen { width, live }, _) => {
            // All of it is there, unless it has to be wrapped again for another width.
            app.take_done();
            app.width = width;
            screen.resume(live);
            // What is wrong since sleeping is not on the terminal yet.
            if !app.setup.shared.problems.is_empty() {
                let problems = app.setup.shared.problems.join("\n");
                app.note(&problems, Style::new().fg(Color::Yellow));
            }
            if let Some(waiting) = approval::waiting() {
                app.add(Item::Changes(waiting));
            }
        }
    }
    Ok(app)
}

/// Woken only to wrap again for the new size. Once that is drawn, sleep again,
/// unless a key or a message arrived meanwhile, which `sleep` does instead.
async fn sleep_again(app: &mut App, raw: &RawMode, screen: &mut Screen<Stdout>, inputs: &mut Inputs) -> anyhow::Result<()> {
    if app.reflow_at.is_some() {
        until(app.reflow_at).await;
        app.draw(screen)?;
    }
    // sleep() stays awake if a key or an event arrived meanwhile; one of those may
    // be from starting, so try again while it is still free to sleep.
    for _ in 0..3 {
        if !app.can_sleep() || app.sleep(raw, screen, inputs).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// Build a reload and say how that went. Gives what to restart into now, if it is
/// not to wait, and `Cancelled` when this odla goes on.
async fn build(app: &mut App, reload: Reload, screen: &mut Screen<Stdout>, inputs: &mut Inputs, signals: &mut Signals) -> anyhow::Result<Waited<PathBuf>> {
    let Reload { build, quick, all, force, only_ghost, .. } = reload;
    app.building = Some(Instant::now());
    app.draw(screen)?;
    let installed = wait_install(app, screen, inputs, signals, &build, quick).await?;
    app.building = None;
    match installed {
        Waited::Gone => return Ok(Waited::Gone),
        Waited::Cancelled => app.note("Reload cancelled.", dim()),
        Waited::Done(Ok(_)) if only_ghost => {}
        Waited::Done(Ok(binary)) => {
            if all {
                let (told, missed) = restart_others(&binary).await;
                app.note(&format!("{told} other sessions reload once they are free."), dim());
                if missed > 0 {
                    app.note(&format!("{missed} did not answer; use /reload there."), Style::new().fg(Color::Yellow));
                }
            }
            if force {
                return Ok(Waited::Done(binary));
            }
            // What came in during the build, such as a trigger,
            // may have started a turn.
            app.restart = Some((binary, true));
        }
        Waited::Done(Err(error)) => app.note(&format!("{error:#}"), Style::new().fg(Color::Red)),
    }
    Ok(Waited::Cancelled)
}

/// `argument` as it can be pasted into a shell command: quoted when it has a space or similar,
/// which the text of `--append-system-prompt` may.
fn word(argument: &str) -> String {
    if argument.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte)) {
        argument.to_owned()
    } else {
        String::from_utf8_lossy(&odla_core::tools::shell_quote(std::ffi::OsStr::new(argument))).into_owned()
    }
}

fn say_how_to_resume(app: &App) {
    // A session without a prompt has no file.
    if app.session.exists() {
        let name = Session::name(&app.setup.cwd, &app.session);
        // An id needs no quotes.
        let name = if name == app.session {
            String::from_utf8_lossy(&odla_core::tools::shell_quote(name.as_os_str())).into_owned()
        } else {
            name.display().to_string()
        };
        let more: String = app.setup.shared.arguments().map(|argument| format!(" {}", word(&argument))).collect();
        // On a line of its own, a triple click selects the command.
        println!("\x1b[2mTo resume this session:\x1b[0m\n{}{more} --session {name}", env!("CARGO_PKG_NAME"));
    }
}

/// Build and install a reload, drawn while it runs, until it is done or the
/// user cancels it with Esc or Ctrl+C. Nothing else is listened to: what
/// comes in meanwhile waits, as it did in the loop this was.
async fn wait_install(
    app: &mut App,
    screen: &mut Screen<Stdout>,
    inputs: &mut Inputs,
    signals: &mut Signals,
    build: &reload::Build,
    quick: bool,
) -> anyhow::Result<Waited<anyhow::Result<PathBuf>>> {
    let install = reload::install(build, quick);
    tokio::pin!(install);
    Ok(loop {
        tokio::select! {
            result = &mut install => break Waited::Done(result),
            input = inputs.recv() => match input {
                Some(Ok(Input::Key(key))) if cancels(&key) => break Waited::Cancelled,
                Some(Ok(Input::Resize(..))) => app.draw(screen)?,
                Some(Ok(_)) => {},
                Some(Err(_)) | None => break Waited::Gone,
            },
            () = tokio::time::sleep(SPIN) => app.draw(screen)?,
            () = until(app.reflow_at) => app.draw(screen)?,
            _ = &mut signals.hangup => break Waited::Gone,
            _ = &mut signals.terminate => break Waited::Gone,
        }
    })
}

/// What to sign in to.
pub enum SignIn {
    ChatGpt,
    Server(Arc<Server>),
}

impl SignIn {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Server(server) => &server.name,
        }
    }
}

/// Sign in, opening each page that this gives, until it is done or cancelled as
/// above. A server takes the address that the page ends at from what is pasted.
async fn sign_in(
    app: &mut App,
    screen: &mut Screen<Stdout>,
    inputs: &mut Inputs,
    signals: &mut Signals,
    to: &SignIn,
) -> anyhow::Result<Waited<anyhow::Result<()>>> {
    // With what to say about it.
    let (page_tx, mut page) = mpsc::unbounded_channel::<(String, String)>();
    let (paste, mut pasted) = mpsc::unbounded_channel::<String>();
    let mut show;
    let mut login = match to {
        SignIn::ChatGpt => Box::pin(provider::login(move |page, code| {
            drop(page_tx.send((page.to_owned(), format!("Open {page}\nand enter the code {code}\nEsc cancels."))));
        })),
        SignIn::Server(server) => {
            show = move |page: &str| {
                let about = format!("Sign in at this page:\n{page}\nIf the browser is on another computer, paste the address that it ends at here.");
                drop(page_tx.send((page.to_owned(), about)));
            };
            server.login(&mut show, Box::pin(async move { pasted.recv().await.unwrap_or_default() }))
        }
    };
    app.note(&format!("Signing in to {}", to.name()), dim());
    Ok(loop {
        app.draw(screen)?;
        tokio::select! {
            result = &mut login => break Waited::Done(result),
            Some((page, about)) = page.recv() => {
                open_page(&page);
                app.note(&about, Style::new());
            }
            input = inputs.recv() => match input {
                Some(Ok(Input::Key(key))) if cancels(&key) => break Waited::Cancelled,
                Some(Ok(Input::Paste(text))) => drop(paste.send(text)),
                Some(Ok(_)) => {},
                Some(Err(_)) | None => break Waited::Gone,
            },
            // It is drawn above.
            () = until(app.reflow_at.into_iter().chain(app.recent_at).chain(app.jobs_at).min()) => {}
            _ = &mut signals.hangup => break Waited::Gone,
            _ = &mut signals.terminate => break Waited::Gone,
        }
    })
}

/// Once this is over, `main` starts the next odla. It is the one to get the keys.
fn handed_over(inputs: Inputs, reader: std::thread::JoinHandle<()>) -> anyhow::Result<()> {
    drop(inputs);
    let _ = reader.join();
    Ok(())
}

/// Go on with this session in `binary`. Returns if that fails, and on Windows with `None`
/// when all here has to end first.
async fn restart(raw: RawMode, app: &mut App, screen: &mut Screen<Stdout>, binary: &Path, announce: bool) -> anyhow::Result<Option<RawMode>> {
    if announce {
        app.note("Odla installed. Reloading this session…", dim());
    }
    // Only what is in the editor goes along.
    app.keep_answers();
    app.unstash();
    #[cfg(windows)]
    {
        // Nothing is closed yet, so this odla can still go on.
        if !binary.is_file() {
            app.note(&format!("Could not reload {}: it is not there", binary.display()), Style::new().fg(Color::Red));
            return Ok(Some(raw));
        }
        let mut arguments = reload::arguments(&app.setup, &app.session);
        arguments.extend(reload::reloaded(!announce).map(Into::into));
        let draft = (!app.editor.is_empty()).then(|| app.editor.text());
        handover::set(handover::Next { binary: binary.into(), cwd: app.setup.cwd.clone(), arguments, draft });
        screen.draw(terminal::size()?, &app.take_done(), &[])?;
        screen.title(None)?;
        return Ok(None);
    }
    #[cfg(unix)]
    exec(raw, app, screen, binary, announce).await
}

#[cfg(unix)]
async fn exec(raw: RawMode, app: &mut App, screen: &mut Screen<Stdout>, binary: &Path, announce: bool) -> anyhow::Result<Option<RawMode>> {
    // Carried in a file with no name, made before anything is closed, so failing
    // to carry it leaves this odla running instead of failing at the `exec`.
    let draft = if app.editor.is_empty() {
        None
    } else {
        match sleep::draft_file(&app.editor.text()) {
            Ok(file) => Some(file),
            Err(error) => {
                app.note(&format!("Could not reload {}: {error}", binary.display()), dim());
                return Ok(Some(raw));
            }
        }
    };
    screen.draw(terminal::size()?, &app.take_done(), &[])?;
    // The new process would take ours for the one from before.
    screen.title(None)?;
    drop(raw);
    app.setup.shared.host.close().await;
    app.setup.shared.mcp.close().await;
    let error = reload::exec(binary, &app.setup, &app.session, draft.as_ref(), !announce);
    let raw = RawMode::enter()?;
    app.note(&format!("Could not reload {}: {error}", binary.display()), Style::new().fg(Color::Red));
    Ok(Some(raw))
}

/// Ask whether to trust the project. `false` is to exit instead.
async fn ask(setup: &mut Setup, screen: &mut Screen<Stdout>, inputs: &mut Inputs) -> anyhow::Result<bool> {
    let mut question = Question::new(setup);
    loop {
        let size = terminal::size()?;
        screen.draw(size, &[], &question.lines(size.0.max(1).into()))?;
        match inputs.recv().await {
            Some(Ok(Input::Key(key))) if key.kind != KeyEventKind::Release => {
                if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('c' | 'd')) {
                    screen.draw(size, &[], &[])?;
                    return Ok(false);
                }
                if !matches!(question.key(key, setup)?, Answer::Wait) {
                    return Ok(true);
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return Ok(false),
        }
    }
}

/// How a wait that a key can end turned out. `Gone` is the terminal or a
/// signal, where the caller returns at once, as each wait did on the spot.
enum Waited<T> {
    Done(T),
    Cancelled,
    Gone,
}

/// Whether `key` ends such a wait: Esc, or Ctrl+C, on press and repeat.
fn cancels(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && (key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)))
}

/// Wait until `at`, or for ever without one.
pub async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_and_ctrl_c_cancel_a_wait_but_a_release_does_not() {
        assert!(cancels(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(cancels(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!cancels(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)));
        assert!(!cancels(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        let mut release = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(!cancels(&release));
    }

    #[test]
    fn words_that_need_quoting_get_it() {
        assert_eq!(word("--agent=scout"), "--agent=scout");
        assert_eq!(word("--append-system-prompt=You review."), "'--append-system-prompt=You review.'");
        assert_eq!(word("--append-system-prompt=it's"), "'--append-system-prompt=it'\\''s'");
    }
}
