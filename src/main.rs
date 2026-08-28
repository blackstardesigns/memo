use std::io::{self, Stdout, Write};
use std::time::Duration;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

mod app;
mod audio;
mod config;
mod dictation;
mod llm;
mod note;
mod search;
mod server;
mod setup;
mod storage;
#[cfg(test)]
mod testutil;
mod theme;
mod ui;
mod update;

use app::App;
use config::Config;
use storage::Store;

#[derive(Parser)]
#[command(
    name = "memo",
    version,
    about = "Terminal note-taker with local AI refinement (MLX/Ollama) and offline dictation."
)]
struct Cli {
    /// Re-run the local LLM server setup (choose MLX or Ollama) and update the config.
    #[arg(long)]
    setup: bool,
    /// Print the man page (roff) to stdout and exit. Used by the installer to
    /// generate memo.1 from this same Cli definition; not for interactive use.
    #[arg(long, hide = true)]
    man: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Show or edit the configuration file
    Config {
        /// Print the path to the config file
        #[arg(long)]
        path: bool,
        /// Open the config file in $EDITOR
        #[arg(long)]
        edit: bool,
    },
    /// Update memo to the latest release.
    Update {
        /// Include pre-releases (rc / alpha / beta), not just stable versions.
        #[arg(long)]
        pre: bool,
        /// Only check whether an update is available; don't install it.
        #[arg(long)]
        check: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.man {
        return print_man_page();
    }
    if cli.setup {
        return setup::run();
    }
    match cli.command {
        Some(Commands::Config { path, edit }) => run_config(path, edit),
        Some(Commands::Update { pre, check }) => update::run(pre, check),
        None => run_tui(),
    }
}

fn print_man_page() -> Result<()> {
    let mut buf = Vec::new();
    clap_mangen::Man::new(Cli::command()).render(&mut buf)?;
    io::stdout().write_all(&buf)?;
    Ok(())
}

fn run_config(path: bool, edit: bool) -> Result<()> {
    // Ensure the file exists (creates it with defaults if needed).
    let _ = Config::load_or_create()?;
    let cfg_path = config::config_path();

    if path {
        println!("{}", cfg_path.display());
        return Ok(());
    }
    if edit {
        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
        std::process::Command::new(editor).arg(&cfg_path).status()?;
        return Ok(());
    }
    println!("# {}", cfg_path.display());
    print!("{}", std::fs::read_to_string(&cfg_path)?);
    Ok(())
}

fn run_tui() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let data_dir = cfg.resolved_data_dir()?;
    let store = Store::new(data_dir)?;

    let mut app = App::new(cfg, store);

    let (mut terminal, release_seed) = setup_terminal()?;
    // Seed the gesture recognizer; it upgrades to "releases supported" on the first
    // real release event regardless of this guess.
    app.set_release_supported(release_seed);
    // Paint the first frame before the (up to 500ms) server-start probe below, so
    // the user sees the app immediately instead of staring at a blank terminal.
    // Capture-then-restore-then-propagate so a draw failure here still leaves the
    // terminal (raw mode / alternate screen) restored before the error bubbles up.
    // `.map(|_| ())` drops the returned `CompletedFrame` (which borrows
    // `terminal`) so `restore_terminal` can borrow it again below.
    let first_draw = terminal.draw(|f| ui::draw(f, &mut app)).map(|_| ());
    if first_draw.is_err() {
        restore_terminal(&mut terminal)?;
        first_draw?;
    }

    // Start the local model server now in load-at-startup mode; on-demand mode
    // defers it to the first refine. The app owns the guard and stops it on quit.
    app.start_managed_server_if_eager();
    // Prefetch the speech model in the background now (download it if missing,
    // then load it) so dictation just works by the time the user gets to it —
    // even on a fresh install. Runs on the dictation worker thread; silent.
    app.prefetch_dictation();

    let result = run_loop(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;

    // Stop the managed server now that the terminal is restored (no-op if none is
    // running, e.g. on-demand mode already shut it down). Synchronous so it is
    // signalled before the process exits.
    app.stop_managed_server();
    // Join the dictation worker so the whisper.cpp Metal context is fully torn
    // down before C++ atexit handlers run — avoids a Metal assertion on exit.
    app.join_dictation_thread();
    result
}

/// Sets up the terminal and returns it along with the best initial guess at
/// whether key Press/Repeat/Release events will be reported (the Kitty keyboard
/// protocol, needed for hold-to-talk dictation).
///
/// We push the enhancement flag *unconditionally* (rather than gating on the
/// capability query, which is unreliable — it can answer "no" even where releases
/// work, e.g. some Ghostty setups) on every terminal EXCEPT Warp. Warp's Kitty
/// keyboard-protocol support is incomplete and corrupts input while the flag is
/// active — most visibly, pastes arrive with dropped/reordered characters. Other
/// terminals either implement it correctly (Ghostty, kitty, WezTerm) or ignore
/// the CSI push entirely (Terminal.app), so paste is fine there. On Warp we skip
/// the push; hold-to-talk dictation falls back to the key-repeat heuristic (the
/// same path used on any terminal without the protocol). The returned bool is
/// only a seed — `App` upgrades it to true the moment a real release event
/// arrives (see `App::on_key_event`).
fn setup_terminal() -> Result<(Terminal<CrosstermBackend<Stdout>>, bool)> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;

    let is_warp = std::env::var("TERM_PROGRAM")
        .map(|v| v == "WarpTerminal")
        .unwrap_or(false);
    let release_seed = if is_warp {
        false
    } else {
        let seed = supports_keyboard_enhancement().unwrap_or(false);
        // Only REPORT_EVENT_TYPES — enough to distinguish Press/Repeat/Release
        // without REPORT_ALL_KEYS_AS_ESCAPE_CODES, which would change how existing
        // keys (Tab, Esc, Alt+\, Ctrl combos) are reported.
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::REPORT_EVENT_TYPES)
        );
        seed
    };
    set_panic_hook();
    Ok((Terminal::new(CrosstermBackend::new(stdout))?, release_seed))
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    // Pop unconditionally — we always push; popping when nothing was pushed (or on
    // a terminal that ignored the push) is a harmless no-op.
    let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    let _ = execute!(terminal.backend_mut(), DisableBracketedPaste);
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

/// Restore the terminal on panic so the user isn't left in a broken alt-screen.
fn set_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original(info);
    }));
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    // Set NOTE_DEBUG_KEYS=1 to log every key event (kind/code/modifiers) to
    // <config_dir>/keys-debug.log — handy for diagnosing whether the terminal
    // delivers Release events for dictation.
    let debug_keys = std::env::var_os("NOTE_DEBUG_KEYS").is_some();
    let mut last_view = view_key(app);
    while !app.should_quit {
        // On a view change (screen, modal, drawer, or folder), force a full
        // repaint. ratatui only rewrites cells it thinks changed, so a glyph the
        // terminal drew wider than its cell can leave a "ghost" half-cell that the
        // diff never clears; clearing on transitions wipes those stale cells.
        let view = view_key(app);
        if view != last_view {
            terminal.clear()?;
            last_view = view;
        }
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(100))? {
            // Drain the whole input burst before repainting. A large paste can queue
            // thousands of events (a bracketed paste split into chunks, or — on
            // terminals that deliver it as a key stream — one event per character).
            // Handling them one-per-frame with a full repaint between each is slow
            // enough that the pty input buffer overflows and bytes are lost, which
            // corrupts the paste (dropped/fused characters). Processing the burst in
            // a tight read loop, then painting once, keeps up with the terminal.
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        if debug_keys {
                            log_key_event(&key);
                        }
                        // Forward every kind (Press/Repeat/Release). on_key_event routes
                        // the dictation key to the gesture recognizer and everything else
                        // through the normal Press/Repeat dispatch.
                        app.on_key_event(key);
                    }
                    // A clipboard paste (bracketed paste) arrives as one event with the
                    // full text — insert it directly so multi-line pastes are instant.
                    Event::Paste(text) => app.on_paste(text),
                    _ => {}
                }
                // Stop as soon as the buffer is momentarily empty (end of the burst),
                // so on_tick and the repaint still run promptly between bursts.
                if app.should_quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        app.on_tick();
    }
    Ok(())
}

/// Append a key event to the debug log (enabled via NOTE_DEBUG_KEYS).
fn log_key_event(key: &event::KeyEvent) {
    use std::io::Write;
    let path = config::config_dir().join("keys-debug.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            f,
            "{:?} code={:?} mods={:?}",
            key.kind, key.code, key.modifiers
        );
    }
}

/// Identity of the current view; a change between frames triggers a full repaint.
fn view_key(app: &App) -> (crate::app::Screen, bool, bool, Option<String>) {
    (
        app.screen,
        !matches!(app.modal, crate::app::Modal::None),
        app.drawer_open,
        app.current_folder.clone(),
    )
}

#[cfg(test)]
mod smoke {
    //! Headless rendering tests: drive the app with synthetic key events against a
    //! `TestBackend` and assert the draw + update paths never panic.
    use super::*;
    use crate::app::{EditorView, Focus, ListItem, RefineStatus, Screen};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;

    fn test_app() -> App {
        let dir = crate::testutil::TempDir::new("ant-ui");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);
        app.test_temp_guard = Some(dir);
        app
    }

    /// App wired to a looping mock chat-completions server that always returns `body`.
    fn app_with_server(body: &'static str) -> App {
        app_with_server_cfg(body, |_| {})
    }

    /// Like [`app_with_server`], but `tweak` can adjust the config first (e.g. to
    /// switch on on-demand mode). `auto_start_server` is forced off so a test never
    /// launches — or adopts via the pid file — a real model server: the mock here
    /// *is* the server.
    fn app_with_server_cfg(body: &'static str, tweak: impl FnOnce(&mut Config)) -> App {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mock_server = crate::testutil::MockServer::spawn(listener, move |mut stream| {
            crate::testutil::drain_http_request(&mut stream);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });
        let dir = crate::testutil::TempDir::new("ant-refine");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut cfg = Config {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            request_timeout_secs: 5,
            auto_start_server: false,
            ..Config::default()
        };
        tweak(&mut cfg);
        let mut app = App::new(cfg, store);
        app.test_temp_guard = Some(dir);
        app.test_mock_server = Some(mock_server);
        app
    }

    fn wait_for_refine(app: &mut App) {
        for _ in 0..300 {
            app.on_tick();
            if app.refine_status() != RefineStatus::Refining {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("refine did not complete in time");
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                app.on_key(code(KeyCode::Enter));
            } else {
                app.on_key(key(c));
            }
        }
    }

    /// Clear a prefilled modal input buffer.
    fn clear_input(app: &mut App) {
        for _ in 0..80 {
            app.on_key(code(KeyCode::Backspace));
        }
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn code(k: KeyCode) -> KeyEvent {
        KeyEvent::new(k, KeyModifiers::NONE)
    }

    fn render(app: &mut App) {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| ui::draw(f, app)).unwrap();
    }

    #[test]
    fn drives_all_screens_without_panicking() {
        let mut app = test_app();
        render(&mut app); // empty list

        app.on_key(ctrl('h')); // help modal (Ctrl+H)
        render(&mut app);
        app.on_key(code(KeyCode::Esc)); // close help

        app.on_key(key('n')); // new note -> editor
        render(&mut app);
        for c in "# Title\n- item".chars() {
            if c == '\n' {
                app.on_key(code(KeyCode::Enter));
            } else {
                app.on_key(key(c));
            }
        }
        render(&mut app);

        app.on_key(ctrl('t')); // edit-title modal
        render(&mut app);
        app.on_key(code(KeyCode::Enter));

        app.on_key(ctrl('e')); // export modal
        render(&mut app);
        assert!(matches!(app.modal, crate::app::Modal::Export(_)));
        app.on_key(code(KeyCode::Esc)); // cancel export

        app.on_key(code(KeyCode::Esc)); // back to list (persists the note)
        render(&mut app);
        assert_eq!(app.notes.len(), 1);

        app.on_key(key('/')); // search
        app.on_key(key('T'));
        render(&mut app);
        // The note title contains "T" (from the auto-titled "Untitled …"), so
        // at least one tile remains visible; searching for something absent clears the list.
        assert!(!app.items.is_empty(), "a matching note should remain visible");
        app.on_key(code(KeyCode::Esc)); // cancel search — restores all tiles
        assert_eq!(app.items.len(), 1, "all notes visible again after Esc");
    }

    #[test]
    fn search_opens_highlighted_note_and_dismisses_cleanly() {
        let mut app = test_app();
        // Two notes so an active search visibly filters the grid. "alph" matches
        // only "alpha" ("beta" ends in 'a', so a bare "a" would match both).
        for body in ["alpha", "beta"] {
            app.on_key(key('n'));
            typed(&mut app, body);
            app.on_key(code(KeyCode::Esc));
        }
        assert_eq!(app.items.len(), 2);

        // `/` opens search; a second `/` dismisses it immediately.
        app.on_key(key('/'));
        assert!(matches!(app.focus, Focus::Search));
        app.on_key(key('/'));
        assert!(matches!(app.focus, Focus::Tiles));
        assert!(app.search_query.is_empty());
        assert_eq!(app.items.len(), 2);

        // Esc from the search bar also dismisses — and must not prompt to quit.
        app.on_key(key('/'));
        typed(&mut app, "alph");
        assert_eq!(app.search_query, "alph");
        assert_eq!(app.items.len(), 1, "search filters to the matching note");
        app.on_key(code(KeyCode::Esc));
        assert!(matches!(app.focus, Focus::Tiles));
        assert!(app.search_query.is_empty(), "Esc clears the search query");
        assert!(
            matches!(app.modal, crate::app::Modal::None),
            "Esc on an active search must dismiss it, not open the quit prompt"
        );
        assert!(!app.should_quit);
        assert_eq!(app.items.len(), 2, "all notes visible again after Esc");

        // Enter from the search bar opens the highlighted result directly...
        app.on_key(key('/'));
        typed(&mut app, "alph");
        assert_eq!(app.items.len(), 1);
        app.on_key(code(KeyCode::Enter));
        assert!(app.editing.is_some(), "Enter opens the highlighted note");
        assert_eq!(app.editing.as_ref().unwrap().content, "alpha");

        // ...and returning from it dismisses the search in the background: the
        // list shows the full, unfiltered set with no query left active.
        app.on_key(code(KeyCode::Esc));
        assert!(app.editing.is_none());
        assert!(
            app.search_query.is_empty(),
            "search is gone after returning from a note"
        );
        assert!(matches!(app.focus, Focus::Tiles));
        assert_eq!(app.items.len(), 2);
    }

    #[test]
    fn search_with_multiple_matches_needs_enter_to_reach_the_grid() {
        let mut app = test_app();
        // Three notes sharing "zzz" so a search leaves more than one match —
        // which of them Enter/arrows should act on is ambiguous until the
        // user picks one.
        for body in ["zzz-alpha", "zzz-beta", "zzz-gamma"] {
            app.on_key(key('n'));
            typed(&mut app, body);
            app.on_key(code(KeyCode::Esc));
        }
        assert_eq!(app.items.len(), 3);

        app.on_key(key('/'));
        typed(&mut app, "zzz");
        assert_eq!(app.items.len(), 3, "all three notes match");
        assert!(matches!(app.focus, Focus::Search));

        // Arrow keys are inert while the search bar still owns the keyboard
        // and more than one result is showing.
        let selected_before = app.selected;
        app.on_key(code(KeyCode::Right));
        app.on_key(code(KeyCode::Down));
        assert_eq!(
            app.selected, selected_before,
            "arrows don't move a hidden selection while search owns the keyboard"
        );

        // Enter hands the keyboard to the grid instead of opening a note,
        // since it's ambiguous which of the three matches was meant.
        app.on_key(code(KeyCode::Enter));
        assert!(matches!(app.focus, Focus::Tiles));
        assert!(
            app.editing.is_none(),
            "Enter focuses the grid rather than opening a note when matches are ambiguous"
        );
        assert_eq!(app.search_query, "zzz");

        // Now arrow keys move the highlighted match across the grid.
        let start = app.selected;
        app.on_key(code(KeyCode::Right));
        assert_ne!(
            app.selected, start,
            "Right moves the selection once the grid has focus"
        );

        // Esc steps back to the search bar first — the search stays active...
        app.on_key(code(KeyCode::Esc));
        assert!(matches!(app.focus, Focus::Search));
        assert_eq!(
            app.search_query, "zzz",
            "one Esc returns to the search bar without clearing it"
        );
        assert_eq!(app.items.len(), 3);

        // ...and a second Esc dismisses the search entirely.
        app.on_key(code(KeyCode::Esc));
        assert!(matches!(app.focus, Focus::Tiles));
        assert!(app.search_query.is_empty(), "second Esc clears the search");
        assert_eq!(app.items.len(), 3);
    }

    #[test]
    fn ctrl_c_quits_immediately_without_a_confirmation_prompt() {
        let mut app = test_app();
        app.on_key_event(ctrl('c'));
        assert!(app.should_quit);
        assert!(
            matches!(app.modal, crate::app::Modal::None),
            "Ctrl+C must not show the 'Quit memo?' prompt that q uses"
        );
    }

    #[test]
    fn ctrl_q_saves_the_open_note_before_quitting() {
        let mut app = test_app();
        app.on_key(key('n')); // new note -> editor
        typed(&mut app, "urgent note");
        app.on_key_event(ctrl('q'));
        assert!(app.should_quit);
        assert!(app.editing.is_none(), "editor is closed on the way out");
        assert!(matches!(app.screen, Screen::List));
        assert_eq!(app.notes.len(), 1, "the note was saved before quitting");
        assert_eq!(app.notes[0].content, "urgent note");
    }

    #[test]
    fn ctrl_c_quits_even_with_a_modal_open() {
        let mut app = test_app();
        app.on_key(ctrl('f')); // opens the new-folder modal
        assert!(!matches!(app.modal, crate::app::Modal::None));
        app.on_key_event(ctrl('c'));
        assert!(app.should_quit, "Ctrl+C must override any open modal");
    }

    #[test]
    fn refine_auto_titles_and_makes_refined_editable() {
        let mut app = app_with_server(
            r##"{"choices":[{"message":{"content":"# Groceries\n- milk\n- eggs"}}]}"##,
        );

        app.on_key(key('n')); // new note
        typed(&mut app, "buy milk and eggs");
        app.on_key(ctrl('r')); // refine
        wait_for_refine(&mut app);

        assert_eq!(app.refine_status(), RefineStatus::Done);
        let note = app.editing.as_ref().unwrap();
        assert_eq!(note.refined.as_deref(), Some("# Groceries\n- milk\n- eggs"));
        assert_eq!(note.meta.title, "Groceries"); // auto-titled from the refined heading
        assert!(!note.meta.title_custom);
        assert!(matches!(app.editor_view, EditorView::Refined));
        // The refined view is editable: its text is loaded into the editor textarea.
        assert_eq!(
            app.textarea.lines().join("\n"),
            "# Groceries\n- milk\n- eggs"
        );
        render(&mut app);

        // Edit the refined text and toggle to original and back — edits must persist.
        typed(&mut app, "\n- bread");
        app.on_key(code(KeyCode::Tab)); // -> original
        assert!(matches!(app.editor_view, EditorView::Original));
        assert_eq!(app.editing.as_ref().unwrap().content, "buy milk and eggs");
        app.on_key(code(KeyCode::Tab)); // -> refined
        assert!(app.textarea.lines().join("\n").contains("- bread"));
    }

    #[test]
    fn typing_during_inflight_refine_is_not_lost() {
        let mut app = app_with_server(r##"{"choices":[{"message":{"content":"# Groceries\n- milk"}}]}"##);

        app.on_key(key('n')); // new note
        typed(&mut app, "buy milk");
        app.on_key(ctrl('r')); // kick off refine; the editor stays live
        // Keep typing before the background thread's result is polled — these
        // keystrokes must survive the refine completing.
        typed(&mut app, " and eggs");
        wait_for_refine(&mut app);

        assert_eq!(app.refine_status(), RefineStatus::Done);
        assert_eq!(
            app.editing.as_ref().unwrap().content,
            "buy milk and eggs",
            "edits typed during an in-flight refine must be synced, not discarded"
        );
    }

    #[test]
    fn esc_during_inflight_refine_cancels_and_leaves() {
        let mut app =
            app_with_server(r##"{"choices":[{"message":{"content":"# Groceries\n- milk"}}]}"##);

        app.on_key(key('n')); // new note
        typed(&mut app, "buy milk");
        app.on_key(ctrl('r')); // kick off refine
        assert_eq!(app.refine_status(), RefineStatus::Refining);

        // Esc is the only way out of the editor, so it must work even mid-refine:
        // it cancels the in-flight request (dropping the receiver) and leaves.
        app.on_key(code(KeyCode::Esc));
        assert!(matches!(app.screen, Screen::List));
        assert_eq!(app.refine_status(), RefineStatus::Idle);

        // A late-arriving answer lands on the now-closed channel and is ignored:
        // draining ticks must not resurrect the refine or panic.
        for _ in 0..50 {
            app.on_tick();
        }
        assert_eq!(app.refine_status(), RefineStatus::Idle);
        assert!(matches!(app.screen, Screen::List));
    }

    #[test]
    fn export_to_an_existing_file_requires_confirmation() {
        let mut app = test_app();
        let dir = crate::testutil::TempDir::new("ant-export");
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("existing.md");
        std::fs::write(&dest, "pre-existing content").unwrap();

        app.on_key(key('n'));
        typed(&mut app, "my note");
        app.on_key(ctrl('s')); // sync the typed text into the note before exporting
        app.on_key(ctrl('e')); // export modal, prefilled with a default path
        // The default path (cwd + timestamped slug) can exceed clear_input's 80
        // backspaces, so clear it twice to guarantee the buffer is empty.
        clear_input(&mut app);
        clear_input(&mut app);
        typed(&mut app, &dest.to_string_lossy());
        app.on_key(code(KeyCode::Enter));

        // The file already exists — it must not be clobbered without confirmation.
        assert!(matches!(
            app.modal,
            crate::app::Modal::ConfirmOverwriteExport(_)
        ));
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "pre-existing content"
        );

        app.on_key(key('y')); // confirm overwrite
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "my note");
    }

    #[test]
    fn refine_keeps_user_set_title() {
        let mut app =
            app_with_server(r##"{"choices":[{"message":{"content":"# Auto Title\nbody"}}]}"##);

        app.on_key(key('n'));
        typed(&mut app, "some content");
        // User sets a custom title (clear the prefilled default first).
        app.on_key(ctrl('t'));
        clear_input(&mut app);
        typed(&mut app, "My Title");
        app.on_key(code(KeyCode::Enter));
        assert!(app.editing.as_ref().unwrap().meta.title_custom);
        assert_eq!(app.editing.as_ref().unwrap().meta.title, "My Title");

        app.on_key(ctrl('r')); // refine
        wait_for_refine(&mut app);

        // Title must NOT be overwritten by the refined heading.
        assert_eq!(app.editing.as_ref().unwrap().meta.title, "My Title");
    }

    #[test]
    fn on_demand_mode_refines_and_ticks_cleanly() {
        // With server_on_demand on (and a zero idle window so shutdown is immediate),
        // refining still works against an already-running server, and the post-refine
        // idle-shutdown path runs without panicking. `note` manages no process here
        // (auto_start_server is forced off in the helper), so nothing is launched.
        let mut app = app_with_server_cfg(
            r##"{"choices":[{"message":{"content":"# Done\n- ok"}}]}"##,
            |cfg| {
                cfg.server_on_demand = true;
                cfg.server_idle_timeout_secs = 0;
            },
        );

        app.on_key(key('n'));
        typed(&mut app, "raw note");
        app.on_key(ctrl('r'));
        wait_for_refine(&mut app);

        assert_eq!(app.refine_status(), RefineStatus::Done);
        assert_eq!(
            app.editing.as_ref().unwrap().refined.as_deref(),
            Some("# Done\n- ok")
        );
        // The idle-shutdown bookkeeping (a no-op when no server is owned) must keep
        // the app healthy across ticks.
        app.on_tick();
        assert!(!app.should_quit);
    }

    #[test]
    fn autosaves_after_debounce() {
        let dir = crate::testutil::TempDir::new("ant-autosave");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);

        app.on_key(key('n'));
        typed(&mut app, "autosaved content");
        // Never press Ctrl+S or Esc; just let the debounce elapse and tick.
        std::thread::sleep(Duration::from_millis(850));
        app.on_tick();

        let reloaded = Store::new(dir.to_path_buf()).unwrap().list().unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].content, "autosaved content");
        app.test_temp_guard = Some(dir);
    }

    #[test]
    fn create_folder_enter_and_add_note() {
        let mut app = test_app();

        // Ctrl+F opens the new-folder prompt; type a title and confirm.
        app.on_key(ctrl('f'));
        typed(&mut app, "Work");
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.folders.len(), 1);
        assert_eq!(app.folders[0].title, "Work");
        let fid = app.folders[0].id.clone();
        // The folder shows as a tile at the top level.
        assert!(matches!(app.items.first(), Some(ListItem::Folder(_))));
        render(&mut app);

        // Enter the folder, then create a note inside it.
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.current_folder.as_deref(), Some(fid.as_str()));
        app.on_key(key('n'));
        typed(&mut app, "inside the folder");
        app.on_key(code(KeyCode::Esc)); // save & back to the folder view

        assert_eq!(app.notes.len(), 1);
        assert_eq!(app.notes[0].meta.folder.as_deref(), Some(fid.as_str()));
        assert!(matches!(app.items.first(), Some(ListItem::Note(_))));
        render(&mut app);

        // Esc leaves the folder; the note now lives inside it, not at the top level.
        app.on_key(code(KeyCode::Esc));
        assert!(app.current_folder.is_none());
        assert_eq!(app.items.len(), 1);
        assert!(matches!(app.items[0], ListItem::Folder(_)));
        assert!(!app.should_quit);
    }

    #[test]
    fn move_loose_note_into_folder() {
        let mut app = test_app();

        // A loose note at the top level.
        app.on_key(key('n'));
        typed(&mut app, "loose note");
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.notes.len(), 1);

        // A folder to move it into.
        app.on_key(ctrl('f'));
        typed(&mut app, "Archive");
        app.on_key(code(KeyCode::Enter));
        let fid = app.folders[0].id.clone();

        // Items are folders-first: [Folder, Note]. Select the note, then move it.
        app.on_key(key('j')); // down to the note
        assert!(matches!(app.items[app.selected], ListItem::Note(_)));
        app.on_key(key('m')); // open the move picker
        app.on_key(code(KeyCode::Down)); // None -> Archive
        app.on_key(code(KeyCode::Enter)); // confirm

        assert_eq!(app.notes[0].meta.folder.as_deref(), Some(fid.as_str()));
        // The note is now inside the folder, so the top level shows only the folder.
        assert_eq!(app.items.len(), 1);
        assert!(matches!(app.items[0], ListItem::Folder(_)));
    }

    #[test]
    fn drawer_expands_folder_and_opens_a_nested_note() {
        let mut app = test_app();

        // A folder with one note inside, plus a loose note at the top level.
        app.on_key(ctrl('f'));
        typed(&mut app, "Work");
        app.on_key(code(KeyCode::Enter));
        let fid = app.folders[0].id.clone();
        app.on_key(code(KeyCode::Enter)); // enter "Work"
        app.on_key(key('n'));
        typed(&mut app, "nested note");
        app.on_key(code(KeyCode::Esc)); // save in folder
        app.on_key(code(KeyCode::Esc)); // back to the top level
        app.on_key(key('n'));
        typed(&mut app, "loose note");
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.notes.len(), 2);

        // d opens the drawer and focuses it. Tree: [Folder Work] [loose note].
        app.on_key(key('d'));
        assert!(app.drawer_open);
        render(&mut app);

        // Expand the folder (cursor starts on it), then step onto its nested note.
        app.on_key(code(KeyCode::Right));
        assert!(app.expanded.contains(&fid));
        render(&mut app);
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Enter)); // open the nested note

        let editing = app.editing.as_ref().expect("a note should be open");
        assert_eq!(editing.meta.folder.as_deref(), Some(fid.as_str()));
        assert!(app.drawer_open); // stays open in state so it's back when we return to the list...
        assert!(app.screen == Screen::Editor);
        render(&mut app); // ...but is never drawn while the editor screen is active
    }

    #[test]
    fn drawer_toggle_is_home_screen_only() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "note one");
        app.on_key(code(KeyCode::Esc));

        // On the home screen, d opens and closes the drawer.
        app.on_key(key('d'));
        assert!(app.drawer_open);
        app.on_key(key('d')); // drawer focused -> d on a leaf closes it
        assert!(!app.drawer_open);

        // In the editor, d is ordinary typed text, not a toggle.
        app.on_key(code(KeyCode::Enter)); // open the note
        let before = app.drawer_open;
        app.on_key(key('d'));
        assert_eq!(app.drawer_open, before);
        assert!(app.textarea.lines().join("\n").contains('d'));
    }

    #[test]
    fn new_note_works_while_drawer_is_open() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "first");
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.notes.len(), 1);

        // Open and focus the drawer.
        app.on_key(key('d'));
        assert!(app.drawer_open);
        assert!(matches!(app.focus, Focus::Drawer));

        // `n` must still create a new note (and enter the editor) with the drawer
        // focused — global commands aren't swallowed by the drawer.
        app.on_key(key('n'));
        assert!(
            matches!(app.screen, crate::app::Screen::Editor),
            "n should open the editor even with the drawer focused"
        );
        assert!(app.editing.is_some());
        typed(&mut app, "from the drawer");
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.notes.len(), 2, "a second note was created from the drawer");
    }

    #[test]
    fn paste_inserts_multiline_text_into_the_note() {
        let mut app = test_app();
        app.on_key(key('n')); // new note -> editor
        app.on_paste("line one\nline two".to_string());
        assert_eq!(app.textarea.lines().join("\n"), "line one\nline two");
    }

    #[test]
    fn paste_normalizes_crlf_in_the_note() {
        // A CRLF paste is normalized — no stray carriage returns end up in the note.
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_paste("a\r\nb".to_string());
        assert_eq!(app.textarea.lines().join("\n"), "a\nb");
    }

    // --- diagnostics for the "pasted text is reordered/mangled" bug ------------
    const BIG_PASTE: &str = "EFFICIENT AND USEFUL PACKAGING DESIGN\n\nWhen it comes to logistics the packaging takes a lot of space in the whole system. As the consumer (common people) and also when talking about B to B system an efficient packaging solution can help both the businesses to grow and expand.\n\nFurthermore this could help other e commerce companies which can increase their sales.\n\nAlso save in freight charges by adapting the usable and efficient packaging.\n\nThese design ideas for the cardboard box.";

    #[test]
    fn paste_large_multiline_block_is_verbatim() {
        // One Event::Paste with the whole clipboard must land byte-for-byte.
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_paste(BIG_PASTE.to_string());
        assert_eq!(app.textarea.lines().join("\n"), BIG_PASTE);
    }

    #[test]
    fn paste_delivered_in_chunks_preserves_order() {
        // If crossterm splits a large paste into several Event::Paste chunks, they
        // must still concatenate in order — even with a tick (autosave/spinner)
        // firing between chunks, which is what the real loop does.
        let mut app = test_app();
        app.on_key(key('n'));
        let mid = BIG_PASTE.char_indices().nth(BIG_PASTE.chars().count() / 2).unwrap().0;
        let (a, b) = BIG_PASTE.split_at(mid);
        app.on_paste(a.to_string());
        app.on_tick();
        app.on_paste(b.to_string());
        assert_eq!(app.textarea.lines().join("\n"), BIG_PASTE);
    }

    #[test]
    fn paste_into_search_filters_notes() {
        let mut app = test_app();
        for body in ["alpha", "beta"] {
            app.on_key(key('n'));
            typed(&mut app, body);
            app.on_key(code(KeyCode::Esc));
        }
        app.on_key(key('/')); // focus the search bar
        app.on_paste("alph".to_string());
        assert_eq!(app.search_query, "alph");
        assert_eq!(app.items.len(), 1, "paste into search filters to the match");
    }

    #[test]
    fn paste_into_title_modal_is_flattened_to_one_line() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(ctrl('t')); // title-edit modal (prefilled)
        clear_input(&mut app); // clear the prefilled default
        app.on_paste("New\nMulti\nLine".to_string());
        app.on_key(code(KeyCode::Enter)); // commit the title
        assert_eq!(app.editing.as_ref().unwrap().meta.title, "New Multi Line");
    }

    #[test]
    fn filter_blocks_matches_label_and_keywords() {
        use crate::app::filter_blocks;
        assert_eq!(filter_blocks("").len(), crate::app::BLOCKS.len());
        let by_label = filter_blocks("todo");
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].label, "To-do list");
        let by_keyword = filter_blocks("checkbox");
        assert_eq!(by_keyword.len(), 1);
        assert_eq!(by_keyword[0].label, "To-do list");
        assert!(filter_blocks("no such block").is_empty());
    }

    #[test]
    fn slash_at_line_start_opens_the_block_palette() {
        let mut app = test_app();
        app.on_key(key('n')); // empty note, editor open, cursor at start
        app.on_key(key('/'));
        assert!(matches!(app.modal, crate::app::Modal::CommandPalette { .. }));
        render(&mut app);
    }

    #[test]
    fn slash_mid_line_stays_a_literal_character() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "http:/");
        assert!(matches!(app.modal, crate::app::Modal::None));
        assert_eq!(app.textarea.lines().join("\n"), "http:/");
    }

    #[test]
    fn slash_after_only_whitespace_on_the_line_opens_the_palette() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "  ");
        app.on_key(key('/'));
        assert!(matches!(app.modal, crate::app::Modal::CommandPalette { .. }));
    }

    #[test]
    fn selecting_the_todo_block_inserts_a_markdown_checkbox() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(key('/'));
        typed(&mut app, "todo");
        app.on_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, crate::app::Modal::None));
        assert_eq!(app.textarea.lines().join("\n"), "- [ ] ");
    }

    #[test]
    fn selecting_change_title_from_the_palette_opens_the_title_edit_modal() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(key('/'));
        typed(&mut app, "change title");
        app.on_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, crate::app::Modal::TitleEdit { .. }));
    }

    #[test]
    fn selecting_refine_note_from_the_palette_starts_a_refine() {
        let mut app = app_with_server(
            r##"{"choices":[{"message":{"content":"refined"}}]}"##,
        );
        app.on_key(key('n'));
        typed(&mut app, "buy milk");
        app.on_key(ctrl('o')); // default palette_key, opens anywhere in the line
        typed(&mut app, "refine note");
        app.on_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, crate::app::Modal::None));
        wait_for_refine(&mut app);
        assert_eq!(app.refine_status(), RefineStatus::Done);
    }

    #[test]
    fn escaping_a_slash_palette_restores_the_typed_text() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(key('/'));
        typed(&mut app, "usr");
        app.on_key(code(KeyCode::Esc));
        assert!(matches!(app.modal, crate::app::Modal::None));
        assert_eq!(app.textarea.lines().join("\n"), "/usr");
    }

    #[test]
    fn enter_on_a_slash_palette_with_no_matches_restores_the_typed_text() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(key('/'));
        typed(&mut app, "zzz");
        app.on_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, crate::app::Modal::None));
        assert_eq!(app.textarea.lines().join("\n"), "/zzz");
    }

    #[test]
    fn backspacing_out_of_an_empty_palette_leaves_no_slash() {
        let mut app = test_app();
        app.on_key(key('n'));
        app.on_key(key('/'));
        app.on_key(code(KeyCode::Backspace));
        assert!(matches!(app.modal, crate::app::Modal::None));
        assert_eq!(app.textarea.lines().join("\n"), "");
    }

    #[test]
    fn escaping_a_key_opened_palette_inserts_nothing() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "hello ");
        app.on_key(ctrl('o')); // default palette_key
        assert!(matches!(app.modal, crate::app::Modal::CommandPalette { .. }));
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.textarea.lines().join("\n"), "hello ");
    }

    #[test]
    fn the_configured_key_opens_the_palette_anywhere_in_a_line() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "mid line");
        app.on_key(ctrl('o'));
        assert!(matches!(app.modal, crate::app::Modal::CommandPalette { .. }));
    }

    #[test]
    fn toggling_a_checkbox_flips_it_and_keeps_the_cursor() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "- [ ] buy milk");
        let cursor_before = app.textarea.cursor();
        app.on_key(ctrl('l')); // default checkbox_key
        assert_eq!(app.textarea.lines().join("\n"), "- [x] buy milk");
        assert_eq!(app.textarea.cursor(), cursor_before);
        app.on_key(ctrl('l'));
        assert_eq!(app.textarea.lines().join("\n"), "- [ ] buy milk");
    }

    #[test]
    fn toggling_a_checkbox_tolerates_extra_space_after_the_bullet() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "-  [ ] buy milk");
        app.on_key(ctrl('l')); // default checkbox_key
        assert_eq!(app.textarea.lines().join("\n"), "-  [x] buy milk");
    }

    #[test]
    fn down_arrow_on_the_last_line_opens_a_new_line_below() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\nline two");
        app.on_key(code(KeyCode::Home)); // first letter of "line two"
        let lines_before = app.textarea.lines().len();

        app.on_key(code(KeyCode::Down));

        assert_eq!(app.textarea.lines().len(), lines_before + 1);
        assert_eq!(app.textarea.lines()[lines_before - 1], "line two");
        assert_eq!(app.textarea.lines()[lines_before], "");
        assert_eq!(app.textarea.cursor(), (lines_before, 0));
    }

    #[test]
    fn down_arrow_above_the_last_line_moves_down_normally() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\nline two\nline three");
        app.on_key(code(KeyCode::Home));
        app.on_key(code(KeyCode::Up)); // now on "line two"
        let lines_before = app.textarea.lines().len();

        app.on_key(code(KeyCode::Down));

        assert_eq!(app.textarea.lines().len(), lines_before, "no line inserted");
        assert_eq!(app.textarea.cursor().0, 2, "moved down to the last line");
    }

    fn repeat(k: KeyCode) -> KeyEvent {
        KeyEvent {
            code: k,
            modifiers: KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Repeat,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    #[test]
    fn holding_down_arrow_at_the_bottom_adds_exactly_one_blank_line() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\nline two");
        let lines_before = app.textarea.lines().len();

        app.on_key_event(code(KeyCode::Down)); // Press
        for _ in 0..5 {
            app.on_key_event(repeat(KeyCode::Down)); // held: Repeat events
        }

        assert_eq!(app.textarea.lines().len(), lines_before + 1);
    }

    #[test]
    fn down_arrow_on_an_already_blank_last_line_adds_nothing() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\n");
        let lines_before = app.textarea.lines().len();

        app.on_key(code(KeyCode::Down));

        assert_eq!(app.textarea.lines().len(), lines_before);
    }

    #[test]
    fn opening_an_existing_note_places_the_cursor_at_the_end() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\nline two\nline three");
        app.on_key(code(KeyCode::Esc)); // save and return to list
        assert!(matches!(app.screen, crate::app::Screen::List));

        app.on_key(code(KeyCode::Enter)); // reopen the note
        assert!(matches!(app.screen, crate::app::Screen::Editor));

        let lines = app.textarea.lines();
        let last_row = lines.len() - 1;
        let last_col = lines[last_row].chars().count();
        assert_eq!(app.textarea.cursor(), (last_row, last_col));
    }

    #[test]
    fn toggling_views_does_not_jump_the_cursor_to_the_last_line() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "line one\nline two\nline three");
        app.editing.as_mut().unwrap().refined = Some("refined text".to_string());

        app.on_key(code(KeyCode::Tab)); // -> refined
        app.on_key(code(KeyCode::Tab)); // -> original
        // Before the fix, `load_view` (via `build_textarea`) always landed the
        // cursor on the last line; toggling views should not do that.
        let lines = app.textarea.lines();
        assert_ne!(app.textarea.cursor().0, lines.len() - 1);
    }

    #[test]
    fn checkbox_key_on_a_non_todo_line_is_a_no_op() {
        let mut app = test_app();
        app.on_key(key('n'));
        typed(&mut app, "just some text");
        app.on_key(ctrl('l'));
        assert_eq!(app.textarea.lines().join("\n"), "just some text");
    }
}
