use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use tui_textarea::{CursorMove, TextArea};

use crate::config::{self, Config, Provider};
use crate::dictation::{self, DictationCmd, DictationMsg, DictationStatus};
use crate::llm::{self, RefineMsg};
use crate::note::{self, Folder, Note};
use crate::search;
use crate::server::ManagedServer;
use crate::storage::{self, Store};
use crate::theme::ResolvedTheme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    List,
    Editor,
}

/// One cell in the list grid: either a folder or a note. Both render as a tile
/// of the same size; the index points into [`App::folders`] / [`App::notes`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ListItem {
    Folder(usize),
    Note(usize),
}

/// Where keyboard input is directed within the list screen.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tiles,
    Search,
    /// The left drawer (notes/folders tree) has the keyboard.
    Drawer,
}

/// One visible row of the drawer's notes/folder tree. Indices point into
/// [`App::folders`] / [`App::notes`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DrawerRow {
    Folder {
        index: usize,
        expanded: bool,
        count: usize,
    },
    /// A note row. `child` is true when it's nested under an expanded folder.
    Note { index: usize, child: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditorView {
    Original,
    Refined,
}

/// State of the LLM refinement, shown in the bottom-right corner.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefineStatus {
    Idle,
    Refining,
    Done,
    Error,
}

/// How long after the last keystroke before the editor autosaves.
const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(800);

/// Mic RMS that maps to a full-height, fully-red listening cursor. Normal speech
/// sits well below this, so the meter spends most of its travel on quieter input.
const LEVEL_FULL_SCALE: f32 = 0.15;
/// Per-tick multiplier for the input-level meter's decay (the envelope "release").
const LEVEL_RELEASE: f32 = 0.55;

/// Modal overlays. The variants carrying a `String` hold an editable input buffer.
pub enum Modal {
    None,
    Help,
    ConfirmDelete,
    /// Confirm deleting a folder (by id); its notes are moved back to the top level.
    ConfirmDeleteFolder(String),
    Error(String),
    Info(String),
    /// Shown when a refine is attempted but the local AI backend isn't ready
    /// (server never started / can't be reached) — typically because the user
    /// skipped `memo --setup` and hasn't installed MLX/Ollama or the model.
    /// Carries provider-specific install + model-download guidance.
    SetupNeeded(String),
    TitleEdit {
        buf: String,
        cursor: usize,
    },
    Export(String),
    /// The path typed into `Export` already exists; confirm before overwriting it.
    ConfirmOverwriteExport(String),
    /// Prompt for a new folder's title.
    NewFolder(String),
    /// Pick a destination folder for a note. `sel` is the highlighted row:
    /// 0 = top level, 1..=folders.len() = that folder.
    MoveNote {
        note_id: String,
        sel: usize,
    },
    ConfirmQuit,
    /// One-shot custom system prompt that overrides `cfg.refine_prompt` for a
    /// single refine call; not persisted anywhere.
    CustomPrompt(String),
    /// Searchable Unicode math / equation symbol picker. `query` filters by symbol
    /// name; `sel` is the highlighted row in the filtered list.
    SymbolPicker { query: String, sel: usize },
    /// Searchable command palette (insertable blocks plus action commands
    /// like "Change title" / "Refine note"). `origin` controls what Esc
    /// leaves behind in the buffer: opened by typing `/`, Esc restores the `/`
    /// plus whatever was typed after it; opened by the configured key, Esc
    /// leaves the buffer untouched.
    CommandPalette {
        query: String,
        sel: usize,
        origin: PaletteOrigin,
    },
}

/// How a [`Modal::CommandPalette`] was opened.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaletteOrigin {
    /// Opened by typing `/` at the start of a line.
    Slash,
    /// Opened by the configured palette key from anywhere in the line.
    Key,
}

/// All available math / equation symbols, each as `(character, searchable names)`.
/// Names are space-separated keywords; the filter matches any substring.
pub const SYMBOLS: &[(char, &str)] = &[
    // Greek lowercase
    ('α', "alpha"),
    ('β', "beta"),
    ('γ', "gamma"),
    ('δ', "delta"),
    ('ε', "epsilon"),
    ('ζ', "zeta"),
    ('η', "eta"),
    ('θ', "theta"),
    ('ι', "iota"),
    ('κ', "kappa"),
    ('λ', "lambda"),
    ('μ', "mu"),
    ('ν', "nu"),
    ('ξ', "xi"),
    ('π', "pi"),
    ('ρ', "rho"),
    ('σ', "sigma"),
    ('τ', "tau"),
    ('υ', "upsilon"),
    ('φ', "phi"),
    ('χ', "chi"),
    ('ψ', "psi"),
    ('ω', "omega"),
    // Greek uppercase
    ('Γ', "Gamma"),
    ('Δ', "Delta"),
    ('Θ', "Theta"),
    ('Λ', "Lambda"),
    ('Ξ', "Xi"),
    ('Π', "Pi"),
    ('Σ', "Sigma"),
    ('Φ', "Phi"),
    ('Ψ', "Psi"),
    ('Ω', "Omega"),
    // Calculus / operators
    ('∑', "sum sigma"),
    ('∏', "product pi"),
    ('∫', "integral"),
    ('∬', "double integral"),
    ('∭', "triple integral"),
    ('∮', "contour integral"),
    ('∂', "partial derivative"),
    ('∇', "nabla del gradient"),
    ('√', "sqrt square root"),
    ('∛', "cube root"),
    ('∜', "fourth root"),
    ('∞', "infinity infty"),
    ('ℏ', "hbar planck"),
    ('∠', "angle"),
    // Arithmetic / relations
    ('±', "plus minus pm"),
    ('∓', "minus plus mp"),
    ('×', "times cross multiply"),
    ('÷', "div division"),
    ('·', "cdot dot multiply"),
    ('°', "degree"),
    ('′', "prime"),
    ('″', "double prime"),
    // Comparators
    ('≤', "leq less than or equal"),
    ('≥', "geq greater than or equal"),
    ('≠', "neq not equal"),
    ('≈', "approx approximately equal"),
    ('≡', "equiv identical congruent"),
    ('≢', "not equiv"),
    ('≪', "much less than"),
    ('≫', "much greater than"),
    ('≺', "prec precedes"),
    ('≻', "succ succeeds"),
    ('∝', "propto proportional"),
    ('∼', "sim similar"),
    // Set notation
    ('∈', "in element of"),
    ('∉', "notin not element"),
    ('∋', "ni contains"),
    ('∅', "emptyset empty"),
    ('∪', "cup union"),
    ('∩', "cap intersection"),
    ('⊂', "subset"),
    ('⊃', "superset"),
    ('⊆', "subseteq subset equal"),
    ('⊇', "supseteq superset equal"),
    ('ℕ', "naturals nat"),
    ('ℤ', "integers"),
    ('ℚ', "rationals"),
    ('ℝ', "reals"),
    ('ℂ', "complex"),
    // Logic
    ('∀', "forall for all"),
    ('∃', "exists there exists"),
    ('∄', "nexists not exists"),
    ('∧', "and wedge"),
    ('∨', "or vee"),
    ('¬', "not negation"),
    ('⊕', "xor oplus"),
    ('⊗', "otimes tensor"),
    ('⊙', "odot"),
    ('⊥', "perp perpendicular bottom"),
    ('⊤', "top"),
    ('⟹', "implies rightarrow double"),
    ('⟺', "iff if and only if biconditional"),
    // Arrows
    ('→', "to rightarrow"),
    ('←', "leftarrow"),
    ('↑', "uparrow"),
    ('↓', "downarrow"),
    ('↔', "leftrightarrow"),
    ('⇒', "Rightarrow"),
    ('⇐', "Leftarrow"),
    ('⇑', "Uparrow"),
    ('⇓', "Downarrow"),
    ('⇔', "Leftrightarrow"),
    ('↦', "mapsto"),
    // Fractions / superscripts
    ('½', "half one half fraction"),
    ('⅓', "third one third fraction"),
    ('¼', "quarter one quarter fraction"),
    ('¾', "three quarters fraction"),
    ('²', "squared superscript 2"),
    ('³', "cubed superscript 3"),
    // Brackets / delimiters
    ('⌈', "lceil ceiling"),
    ('⌉', "rceil ceiling"),
    ('⌊', "lfloor floor"),
    ('⌋', "rfloor floor"),
    ('⟨', "langle left angle bracket"),
    ('⟩', "rangle right angle bracket"),
];

/// Return the subset of [`SYMBOLS`] whose name contains `query` (case-insensitive),
/// or all symbols when `query` is empty.
pub fn filter_symbols(query: &str) -> Vec<(char, &'static str)> {
    let q = query.trim().to_ascii_lowercase();
    SYMBOLS
        .iter()
        .filter(|(ch, name)| {
            if q.is_empty() {
                return true;
            }
            name.to_ascii_lowercase().contains(&q) || ch.to_string() == q
        })
        .copied()
        .collect()
}

/// What selecting a [`Block`] in the command palette does.
pub enum BlockAction {
    /// Insert `template` at the cursor (the original "insert block" behavior).
    Insert,
    /// Open the title-edit modal — same as `Ctrl+T`.
    EditTitle,
    /// Start refining the note — same as `Ctrl+R`.
    Refine,
}

/// One entry offered by the `/` command palette: either an insertable
/// Markdown block, or an action that mirrors an existing keybinding.
pub struct Block {
    /// Shown as the row's primary label.
    pub label: &'static str,
    /// Space-separated search keywords, matched alongside `label`.
    pub keywords: &'static str,
    /// Markdown inserted verbatim at the cursor. Empty when `action` isn't `Insert`.
    pub template: &'static str,
    /// Chars to move the cursor back after inserting `template`, so it lands
    /// inside the block instead of at its end.
    pub back: usize,
    /// What happens when this entry is selected.
    pub action: BlockAction,
}

/// All entries offered by the command palette, in display order.
pub const BLOCKS: &[Block] = &[
    Block {
        label: "Change title",
        keywords: "title rename edit",
        template: "",
        back: 0,
        action: BlockAction::EditTitle,
    },
    Block {
        label: "Refine note",
        keywords: "refine ai polish clean",
        template: "",
        back: 0,
        action: BlockAction::Refine,
    },
    Block {
        label: "To-do list",
        keywords: "todo task checkbox check list",
        template: "- [ ] ",
        back: 0,
        action: BlockAction::Insert,
    },
    Block {
        label: "Comment",
        keywords: "comment hidden note private",
        template: "<!--  -->",
        back: 4,
        action: BlockAction::Insert,
    },
    Block {
        label: "Callout",
        keywords: "callout note important quote",
        template: "> **Note:** ",
        back: 0,
        action: BlockAction::Insert,
    },
    Block {
        label: "Link",
        keywords: "link url href",
        template: "[]()",
        back: 3,
        action: BlockAction::Insert,
    },
    Block {
        label: "Heading",
        keywords: "heading header title h2",
        template: "## ",
        back: 0,
        action: BlockAction::Insert,
    },
    Block {
        label: "Divider",
        keywords: "divider rule separator hr",
        template: "---\n\n",
        back: 0,
        action: BlockAction::Insert,
    },
    Block {
        label: "Code block",
        keywords: "code block fence snippet",
        template: "```\n\n```\n",
        back: 5,
        action: BlockAction::Insert,
    },
    Block {
        label: "Table",
        keywords: "table grid columns",
        template: "| Column 1 | Column 2 |\n| --- | --- |\n| | |\n",
        back: 0,
        action: BlockAction::Insert,
    },
];

/// Return the subset of [`BLOCKS`] whose label or keywords contain `query`
/// (case-insensitive), or all blocks when `query` is empty.
pub fn filter_blocks(query: &str) -> Vec<&'static Block> {
    let q = query.trim().to_ascii_lowercase();
    BLOCKS
        .iter()
        .filter(|b| {
            q.is_empty()
                || b.label.to_ascii_lowercase().contains(&q)
                || b.keywords.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

#[cfg(test)]
mod block_tests {
    use super::*;

    #[test]
    fn block_keywords_are_already_lowercase() {
        // `filter_blocks` lowercases the query and (as of this fix) the
        // keywords before comparing; keeping the source lowercase makes that
        // visible instead of relying on every entry happening to already be.
        for b in BLOCKS {
            assert_eq!(
                b.keywords,
                b.keywords.to_ascii_lowercase(),
                "keywords {:?} must be lowercase",
                b.keywords
            );
        }
    }
}

pub struct App {
    pub cfg: Config,
    pub theme: ResolvedTheme,
    store: Store,

    pub notes: Vec<Note>,
    pub folders: Vec<Folder>,
    /// The folder currently being viewed, or `None` for the top level.
    pub current_folder: Option<String>,
    /// What the grid currently shows (folders + notes), after folder/search scoping.
    pub items: Vec<ListItem>,
    pub selected: usize,
    pub list_columns: usize,

    pub screen: Screen,
    pub focus: Focus,
    pub search_query: String,

    /// Whether the left notes/folders drawer is shown (over the list or editor).
    pub drawer_open: bool,
    /// Folder ids currently expanded in the drawer tree.
    pub expanded: HashSet<String>,
    /// Cursor row within the drawer tree.
    pub drawer_selected: usize,
    /// First visible drawer row; scrolls independently of the main screen.
    pub drawer_scroll: usize,

    pub editor_view: EditorView,
    pub textarea: TextArea<'static>,
    pub editing: Option<Note>,
    editing_is_new: bool,

    pub modal: Modal,
    pub status: String,
    status_clear_at: Option<Instant>,

    refine_rx: Option<Receiver<RefineMsg>>,
    refine_status: RefineStatus,
    /// When `refine_status` is `Done`, the time at which it should revert to
    /// `Idle` so the "Done ✓" footer indicator doesn't linger forever.
    refine_done_clear_at: Option<Instant>,
    spinner_frame: usize,

    /// The local model server whose lifetime we own. In load-at-startup mode this
    /// is set once at launch; in on-demand mode it is started on the first refine
    /// and torn down again after `server_idle_deadline`. `None` when no server is
    /// managed (auto-start off, an unmanaged server already serves the port, or
    /// on-demand and currently shut down).
    server: Option<ManagedServer>,
    /// On-demand mode: when to shut the managed server down for being idle. Set
    /// after each refine completes; cleared when another refine reuses the server.
    server_idle_deadline: Option<Instant>,
    /// Error from a failed eager server start, deferred from launch so the app
    /// opens cleanly. Surfaced as a modal when the user first tries to refine.
    server_start_error: Option<String>,

    /// Speech-to-text dictation. The worker thread is spawned lazily on first use.
    gesture: GestureState,
    /// Parsed once from `cfg.palette_key` / `cfg.checkbox_key` — `None` means
    /// unbound (a typo in the config), rather than silently falling back to F5.
    palette_binding: Option<(KeyCode, KeyModifiers)>,
    checkbox_binding: Option<(KeyCode, KeyModifiers)>,
    dictation_tx: Option<Sender<DictationCmd>>,
    dictation_rx: Option<Receiver<DictationMsg>>,
    dictation_handle: Option<JoinHandle<()>>,
    dictation_status: DictationStatus,
    /// True while the model is loading, so the "ready" flash fires once on
    /// Loading → Ready (not after every dictation).
    dictation_loading: bool,
    /// Smoothed mic input level in [0, 1] while capturing. Fast attack, slow
    /// release (an envelope follower) so the listening cursor reacts instantly to
    /// speech but falls back smoothly during pauses.
    dictation_level: f32,

    dirty: bool,
    last_edit: Option<Instant>,

    pub should_quit: bool,

    /// Test-only: an owning handle to this App's temp data directory, so it's
    /// removed when the App (and thus the test that built it) goes out of
    /// scope — including on a panicking assertion, unlike a manual cleanup
    /// call at the end of the test, which a panic above it would skip.
    #[cfg(test)]
    pub(crate) test_temp_guard: Option<crate::testutil::TempDir>,
    /// Test-only: keeps a mock HTTP server's accept-loop thread alive for
    /// exactly as long as this App, instead of it running until process exit.
    #[cfg(test)]
    pub(crate) test_mock_server: Option<crate::testutil::MockServer>,
}

impl App {
    pub fn new(cfg: Config, store: Store) -> Self {
        let notes = store.list().unwrap_or_default();
        let folders = store.list_folders().unwrap_or_default();
        let theme = ResolvedTheme::from_config(&cfg.theme);
        // Release events are unknown until the terminal is set up; default to the
        // fallback (no release) and let main flip it via `set_release_supported`.
        let gesture = GestureState::new(config::parse_key_binding(&cfg.dictation_key), false);
        let palette_binding = config::parse_key_binding_opt(&cfg.palette_key);
        let checkbox_binding = config::parse_key_binding_opt(&cfg.checkbox_key);
        let mut app = App {
            cfg,
            theme,
            store,
            notes,
            folders,
            current_folder: None,
            items: Vec::new(),
            selected: 0,
            list_columns: 1,
            screen: Screen::List,
            focus: Focus::Tiles,
            search_query: String::new(),
            drawer_open: false,
            expanded: HashSet::new(),
            drawer_selected: 0,
            drawer_scroll: 0,
            editor_view: EditorView::Original,
            textarea: TextArea::default(),
            editing: None,
            editing_is_new: false,
            modal: Modal::None,
            status: String::new(),
            status_clear_at: None,
            refine_done_clear_at: None,
            refine_rx: None,
            refine_status: RefineStatus::Idle,
            spinner_frame: 0,
            server: None,
            server_idle_deadline: None,
            server_start_error: None,
            gesture,
            palette_binding,
            checkbox_binding,
            dictation_tx: None,
            dictation_rx: None,
            dictation_handle: None,
            dictation_status: DictationStatus::Idle,
            dictation_loading: false,
            dictation_level: 0.0,
            dirty: false,
            last_edit: None,
            should_quit: false,
            #[cfg(test)]
            test_temp_guard: None,
            #[cfg(test)]
            test_mock_server: None,
        };
        app.rebuild_items();
        app
    }

    /// Tell the dictation gesture recognizer whether the terminal reports key
    /// release events (Kitty keyboard protocol). With releases, hold-to-talk is
    /// exact; without, it falls back to an auto-repeat/timeout heuristic.
    pub fn set_release_supported(&mut self, supported: bool) {
        self.gesture.set_release_supported(supported);
    }

    /// Current dictation status, shown in the editor footer.
    pub fn dictation_status(&self) -> DictationStatus {
        self.dictation_status
    }

    /// Smoothed mic input level in [0, 1], for the animated listening cursor.
    pub fn dictation_level(&self) -> f32 {
        self.dictation_level
    }

    /// Whether dictation is actively capturing or transcribing (drives the
    /// recording indicator + its spinner animation).
    pub fn dictation_active(&self) -> bool {
        matches!(
            self.dictation_status,
            DictationStatus::Listening | DictationStatus::Live | DictationStatus::Transcribing
        )
    }


    // ---- managed model server ---------------------------------------------

    /// Start the local model server at launch, unless on-demand mode is selected
    /// (in which case it is deferred to the first refine). A failure is stored and
    /// shown when the user first tries to refine, so the app always opens cleanly.
    pub fn start_managed_server_if_eager(&mut self) {
        if self.cfg.server_on_demand {
            return; // lazy: started on the first Ctrl+R, see `ensure_server_started`
        }
        match ManagedServer::start(&self.cfg) {
            Ok(Some(server)) => {
                self.server = Some(server);
                self.set_status(format!(
                    "{} AI server starting — the model may take a moment to load.",
                    self.cfg.provider.label()
                ));
            }
            Ok(None) => {} // auto-start off, or an unmanaged server already serves
            Err(e) => {
                self.server_start_error = Some(format!(
                    "{} AI server did not start:\n\n{e:#}",
                    self.cfg.provider.label()
                ));
            }
        }
    }

    /// Stop the managed server synchronously on quit. A no-op when none is running.
    /// Kept synchronous (and printing after the terminal is restored) so the server
    /// is signalled before the process exits.
    pub fn stop_managed_server(&mut self) {
        if let Some(server) = self.server.take() {
            println!("Stopping {} AI server…", self.cfg.provider.label());
            drop(server); // ManagedServer::drop sends SIGTERM/SIGKILL and clears the pid file
        }
        self.server_idle_deadline = None;
    }

    /// Ensure a managed server is running before an on-demand refine, starting one
    /// lazily if needed. No-op in load-at-startup mode (the server is already up).
    /// Returns an error only if launching the server failed.
    fn ensure_server_started(&mut self) -> Result<()> {
        if !self.cfg.server_on_demand {
            return Ok(());
        }
        // A refine is about to use the server, so cancel any pending idle shutdown.
        self.server_idle_deadline = None;
        if self.server.is_some() {
            return Ok(()); // already warm from a recent refine
        }
        if let Some(server) = ManagedServer::start(&self.cfg)? {
            self.server = Some(server);
            self.set_status(format!(
                "Starting {} AI server — loading the model may take a moment…",
                self.cfg.provider.label()
            ));
        }
        // `None` => auto-start off or an unmanaged server already serves the port;
        // either way the refine proceeds against whatever `base_url` points to.
        Ok(())
    }

    /// In on-demand mode, schedule (or perform) shutdown of the managed server now
    /// that a refine has finished. With a zero idle timeout it stops right away;
    /// otherwise it stays warm until `server_idle_timeout_secs` of inactivity.
    fn schedule_server_idle_shutdown(&mut self) {
        if !self.cfg.server_on_demand || self.server.is_none() {
            return;
        }
        if self.cfg.server_idle_timeout_secs == 0 {
            self.shutdown_server_async();
        } else {
            self.server_idle_deadline =
                Some(Instant::now() + Duration::from_secs(self.cfg.server_idle_timeout_secs));
        }
    }

    /// Tear down the managed server off the UI thread, so the SIGTERM/SIGKILL wait
    /// never stalls rendering. Safe to abandon: a server left half-stopped is
    /// re-adopted and cleaned up via the pid file on the next launch.
    fn shutdown_server_async(&mut self) {
        self.server_idle_deadline = None;
        if let Some(server) = self.server.take() {
            std::thread::spawn(move || drop(server));
        }
    }

    /// Set the transient status-bar message (auto-clears after 3 seconds).
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_clear_at = Some(Instant::now() + Duration::from_secs(3));
    }

    // ---- periodic tick -----------------------------------------------------

    pub fn on_tick(&mut self) {
        self.poll_refine();
        // Ease the input-level meter down each tick (the "release" of the
        // envelope); fresh peaks drained in `poll_dictation` below pull it back up.
        if self.dictation_level > 0.0 {
            self.dictation_level *= LEVEL_RELEASE;
            if self.dictation_level < 0.01 {
                self.dictation_level = 0.0;
            }
        }
        self.poll_dictation();
        // Time-based gesture transitions (start push-to-talk after the hold
        // threshold; synthesize a release when auto-repeats stop in fallback mode).
        let action = self.gesture.on_tick(Instant::now());
        self.apply_gesture(action);
        if self.refine_status == RefineStatus::Refining
            || self.dictation_active()
            || matches!(
                self.dictation_status,
                DictationStatus::Preparing | DictationStatus::Loading
            )
        {
            self.spinner_frame = self.spinner_frame.wrapping_add(1);
        }
        // Auto-clear transient status message.
        if let Some(at) = self.status_clear_at {
            if Instant::now() >= at {
                self.status.clear();
                self.status_clear_at = None;
            }
        }
        // Auto-clear the "Done ✓" refine indicator so it doesn't linger forever.
        if let Some(at) = self.refine_done_clear_at {
            if Instant::now() >= at {
                if self.refine_status == RefineStatus::Done {
                    self.refine_status = RefineStatus::Idle;
                }
                self.refine_done_clear_at = None;
            }
        }
        // On-demand mode: shut the model server down once it has been idle long
        // enough, freeing its memory until the next refine.
        if let Some(deadline) = self.server_idle_deadline {
            if !self.is_refining() && Instant::now() >= deadline {
                self.shutdown_server_async();
                self.set_status("Stopped the AI server to free memory.");
            }
        }
        // Debounced autosave while editing.
        if self.screen == Screen::Editor && self.dirty {
            if let Some(t) = self.last_edit {
                if t.elapsed() >= AUTOSAVE_DEBOUNCE {
                    self.autosave();
                }
            }
        }
    }

    pub fn refine_status(&self) -> RefineStatus {
        self.refine_status
    }

    fn is_refining(&self) -> bool {
        self.refine_status == RefineStatus::Refining
    }

    pub fn spinner(&self) -> char {
        const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        FRAMES[self.spinner_frame % FRAMES.len()]
    }

    fn poll_refine(&mut self) {
        let msg = match &self.refine_rx {
            Some(rx) => match rx.try_recv() {
                Ok(msg) => msg,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.refine_rx = None;
                    self.refine_status = RefineStatus::Idle;
                    self.schedule_server_idle_shutdown();
                    return;
                }
            },
            None => return,
        };
        self.refine_rx = None;
        match msg {
            RefineMsg::Done(text) => {
                // Flush whatever the user has typed since `start_refine` synced
                // (the editor stays live while a refine runs) so it isn't
                // clobbered by the `load_view()` below.
                self.sync_active();
                let mut save_err = None;
                if let Some(note) = self.editing.as_mut() {
                    note.refined = Some(text.clone());
                    // Auto-title from the refined output unless the user set a title.
                    if !note.meta.title_custom {
                        if let Some(t) = note::derive_title(&text) {
                            note.meta.title = t;
                        }
                    }
                    if let Err(e) = self.store.save(note) {
                        save_err = Some(e);
                    }
                }
                self.editor_view = EditorView::Refined;
                self.load_view();
                match save_err {
                    Some(e) => {
                        // The save failed, so the refined text only exists in memory —
                        // keep the buffer dirty so autosave retries instead of losing it.
                        self.dirty = true;
                        self.refine_status = RefineStatus::Error;
                        self.modal = Modal::Error(format!(
                            "Refined successfully, but couldn't save the result:\n\n{e:#}"
                        ));
                    }
                    None => {
                        self.dirty = false;
                        self.refine_status = RefineStatus::Done;
                        self.refine_done_clear_at = Some(Instant::now() + Duration::from_secs(3));
                    }
                }
            }
            RefineMsg::Error(e) => {
                self.refine_status = RefineStatus::Error;
                self.modal = Modal::Error(format!("Couldn't refine:\n\n{e}"));
            }
        }
        // The refine is done (success or failure); in on-demand mode start the
        // idle countdown that eventually frees the server's memory.
        self.schedule_server_idle_shutdown();
    }

    fn autosave(&mut self) {
        if !self.dirty {
            return;
        }
        if let Err(e) = self.save_editing() {
            self.set_status(format!("Couldn't autosave: {e}"));
        }
    }

    // ---- note list helpers -------------------------------------------------

    /// Reload notes and folders from disk, then rebuild the visible grid.
    fn refresh(&mut self) {
        match self.store.list() {
            Ok(n) => self.notes = n,
            Err(e) => {
                self.set_status(format!("Couldn't load notes: {e}"));
                self.notes = Vec::new();
            }
        }
        match self.store.list_folders() {
            Ok(f) => self.folders = f,
            Err(e) => self.set_status(format!("Couldn't load folders: {e}")),
        }
        // A folder we were viewing may have been removed externally.
        if let Some(id) = &self.current_folder {
            if !self.folders.iter().any(|f| &f.id == id) {
                self.current_folder = None;
            }
        }
        self.rebuild_items();
    }

    /// Recompute [`App::items`] for the current folder and search query.
    /// Top level shows folder tiles followed by loose notes; an active search
    /// flattens to matching notes (across all folders at the top level, or within
    /// the open folder). Notes whose folder id no longer exists fall back to the
    /// top level so they can never become unreachable.
    fn rebuild_items(&mut self) {
        let valid: HashSet<&str> = self.folders.iter().map(|f| f.id.as_str()).collect();
        let current = self.current_folder.as_deref();
        let in_container = |n: &Note| match (current, n.meta.folder.as_deref()) {
            (Some(f), nf) => nf == Some(f),
            (None, Some(fid)) => !valid.contains(fid), // orphaned note => top level
            (None, None) => true,
        };

        let mut items = Vec::new();
        let query = self.search_query.trim();
        if query.is_empty() {
            if current.is_none() {
                // Merge folders and loose notes into a single list sorted by
                // effective modified time (newest first). A folder's effective
                // modified time is the most recent note modification inside it,
                // falling back to its creation time when empty.
                let mut entries = Vec::new();
                for (fi, folder) in self.folders.iter().enumerate() {
                    let t = self
                        .notes
                        .iter()
                        .filter(|n| n.meta.folder.as_deref() == Some(folder.id.as_str()))
                        .map(|n| n.meta.modified)
                        .max()
                        .unwrap_or(folder.created);
                    entries.push((t, ListItem::Folder(fi)));
                }
                for (ni, n) in self.notes.iter().enumerate() {
                    if in_container(n) {
                        entries.push((n.meta.modified, ListItem::Note(ni)));
                    }
                }
                entries.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
                items.extend(entries.into_iter().map(|(_, item)| item));
            } else {
                for (i, n) in self.notes.iter().enumerate() {
                    if in_container(n) {
                        items.push(ListItem::Note(i));
                    }
                }
            }
        } else {
            // Best-match-first across all notes; keep only those in scope. At the
            // top level the scope is every note, so notes inside folders stay findable.
            for i in search::filter_indices(&self.notes, query) {
                let n = &self.notes[i];
                let keep = match current {
                    Some(f) => n.meta.folder.as_deref() == Some(f),
                    None => true,
                };
                if keep {
                    items.push(ListItem::Note(i));
                }
            }
        }

        self.items = items;
        if self.selected >= self.items.len() {
            self.selected = self.items.len().saturating_sub(1);
        }
    }

    fn selected_note(&self) -> Option<&Note> {
        match self.items.get(self.selected) {
            Some(ListItem::Note(i)) => self.notes.get(*i),
            _ => None,
        }
    }

    fn selected_folder(&self) -> Option<&Folder> {
        match self.items.get(self.selected) {
            Some(ListItem::Folder(i)) => self.folders.get(*i),
            _ => None,
        }
    }

    /// Notes filed in `folder_id`, newest-first (mirrors the note ordering).
    pub fn folder_notes(&self, folder_id: &str) -> Vec<&Note> {
        self.notes
            .iter()
            .filter(|n| n.meta.folder.as_deref() == Some(folder_id))
            .collect()
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let max = self.items.len() as isize - 1;
        let next = (self.selected as isize + delta).clamp(0, max);
        self.selected = next as usize;
    }

    // ---- editor helpers ----------------------------------------------------

    fn build_textarea(&mut self, content: &str) {
        let lines: Vec<String> = if content.is_empty() {
            vec![String::new()]
        } else {
            content.split('\n').map(|s| s.to_string()).collect()
        };
        // The editor body (block, border, word-wrap, cursor) is rendered in
        // `ui::editor`; the TextArea is only the text/cursor model here.
        let mut ta = TextArea::new(lines);
        ta.set_cursor_line_style(Style::default());
        self.textarea = ta;
    }

    /// The text currently in the editor.
    fn active_content(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// Persist the editor's text back into the note model for the active view.
    fn sync_active(&mut self) {
        let content = self.active_content();
        if let Some(note) = self.editing.as_mut() {
            match self.editor_view {
                EditorView::Original => note.content = content,
                EditorView::Refined => note.refined = Some(content),
            }
        }
    }

    /// Load the note's content for the active view into the editor textarea.
    fn load_view(&mut self) {
        let content = match (&self.editing, self.editor_view) {
            (Some(n), EditorView::Original) => n.content.clone(),
            (Some(n), EditorView::Refined) => n.refined.clone().unwrap_or_default(),
            (None, _) => String::new(),
        };
        self.build_textarea(&content);
    }

    fn reset_refine_state(&mut self) {
        self.refine_rx = None;
        self.refine_status = RefineStatus::Idle;
    }

    fn new_note(&mut self) {
        let mut note = Note::new();
        // A note created while viewing a folder is filed into that folder.
        note.meta.folder = self.current_folder.clone();
        self.editing = Some(note);
        self.editing_is_new = true;
        self.editor_view = EditorView::Original;
        self.load_view();
        self.screen = Screen::Editor;
        self.reset_refine_state();
        self.warmup_dictation();
        self.set_status("New note — start typing");
    }

    fn open_selected(&mut self) {
        if let Some(note) = self.selected_note().cloned() {
            self.open_note(note);
        }
    }

    /// Open `note` in the editor, defaulting to its refined view when one exists.
    fn open_note(&mut self, note: Note) {
        self.editor_view = if note.refined.is_some() {
            EditorView::Refined
        } else {
            EditorView::Original
        };
        self.editing = Some(note);
        self.editing_is_new = false;
        self.load_view();
        // Land at the end of the note rather than the start — picking up
        // where you left off is far more often what you want than rereading
        // from the top. Only `open_note` does this; toggling views or
        // finishing a refine should leave the cursor where it was.
        self.textarea.move_cursor(CursorMove::Bottom);
        self.textarea.move_cursor(CursorMove::End);
        self.screen = Screen::Editor;
        self.reset_refine_state();
        self.warmup_dictation();
        self.status.clear();
    }

    fn save_editing(&mut self) -> Result<()> {
        self.sync_active();
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        if let Some(note) = self.editing.as_mut() {
            if self.editing_is_new && note.content.trim().is_empty() && note.refined.is_none() {
                return Ok(()); // discard an untouched new note
            }
            self.store.save(note)?;
            self.editing_is_new = false;
        }
        Ok(())
    }

    fn leave_editor(&mut self) {
        let result = self.save_editing();
        self.stop_dictation();
        self.editing = None;
        self.editor_view = EditorView::Original;
        self.reset_refine_state();
        // Opening a note from a search dismisses that search in the background:
        // returning to the list shows the full, unfiltered set with no query left
        // active. `refresh` rebuilds the grid below, so clear before it runs.
        self.search_query.clear();
        if self.focus == Focus::Search {
            self.focus = Focus::Tiles;
        }
        self.refresh();
        self.screen = Screen::List;
        if let Err(e) = result {
            self.modal = Modal::Error(format!("Couldn't save the note:\n\n{e:#}"));
        }
    }

    /// Restore what the user typed when the command palette closes without
    /// inserting a block — for `PaletteOrigin::Slash` that's the leading `/`
    /// plus the query, for `PaletteOrigin::Key` there was nothing to restore.
    fn restore_palette_query(&mut self, query: &str, origin: PaletteOrigin) {
        if origin == PaletteOrigin::Slash {
            let restored = format!("/{query}");
            if self.textarea.insert_str(&restored) {
                self.dirty = true;
                self.last_edit = Some(Instant::now());
            }
        }
    }

    /// Open the title-edit modal, prefilled with the note's current title.
    /// Shared by the `Ctrl+T` binding and the "Change title" command palette entry.
    fn open_title_edit(&mut self) {
        let title = self
            .editing
            .as_ref()
            .map(|n| n.meta.title.clone())
            .unwrap_or_default();
        let cursor = title.chars().count();
        self.modal = Modal::TitleEdit { buf: title, cursor };
    }

    fn toggle_view(&mut self) {
        let has_refined = self
            .editing
            .as_ref()
            .map(|n| n.refined.is_some())
            .unwrap_or(false);
        if !has_refined {
            self.set_status("No refined version yet — press Ctrl+R");
            return;
        }
        self.sync_active();
        self.editor_view = match self.editor_view {
            EditorView::Original => EditorView::Refined,
            EditorView::Refined => EditorView::Original,
        };
        self.load_view();
    }

    fn start_refine(&mut self) {
        let prompt = self.cfg.refine_prompt.clone();
        self.start_refine_impl(prompt);
    }

    /// Friendly, provider-specific guidance shown (instead of a raw server error)
    /// when a refine is attempted but the local AI backend never came up — the
    /// usual cause being that setup was skipped, so the model runner or the model
    /// itself isn't installed yet.
    fn setup_needed_message(&self) -> String {
        let model = &self.cfg.model;
        match self.cfg.provider {
            Provider::Mlx => format!(
                "memo refines notes with a local AI model, but the MLX server \
isn't running.\n\n\
To enable refinement:\n\
  1. Install the MLX runner:\n\
       pip install mlx-lm\n\
  2. The default model downloads automatically on your first refine:\n\
       {model}\n\n\
Then press Ctrl+R again. Run `memo --setup` to choose or reconfigure a backend."
            ),
            Provider::Ollama => format!(
                "memo refines notes with a local AI model, but the Ollama server \
isn't running.\n\n\
To enable refinement:\n\
  1. Install Ollama:\n\
       https://ollama.com/download\n\
  2. Download the default model:\n\
       ollama pull {model}\n\n\
Then press Ctrl+R again. Run `memo --setup` to choose or reconfigure a backend."
            ),
        }
    }

    /// Like [`setup_needed_message`], but leads with the *actual* server error
    /// (its reason and the tail of the server log) so a "wrong Python / set venv"
    /// failure is distinguishable from "the runner isn't installed at all". The
    /// generic setup guidance follows below it.
    ///
    /// [`setup_needed_message`]: Self::setup_needed_message
    fn setup_needed_message_with_detail(&self, detail: &str) -> String {
        let detail = detail.trim();
        if detail.is_empty() {
            return self.setup_needed_message();
        }
        format!(
            "{detail}\n\n────────────────────\n\n{}",
            self.setup_needed_message()
        )
    }

    fn start_refine_custom(&mut self, prompt: String) {
        self.start_refine_impl(prompt);
    }

    fn start_refine_impl(&mut self, prompt: String) {
        if self.is_refining() || self.editing.is_none() {
            return;
        }
        // An empty `model` can never refine: the managed MLX server launches
        // model-less and then crashes on every request, which shows up here as a
        // spinner that hangs until the timeout (seen in the wild after a
        // hand-edited config.toml). Fail fast with guidance instead.
        if self.cfg.model.trim().is_empty() {
            self.modal = Modal::SetupNeeded(
                "memo can't refine because `model` is empty in config.toml.\n\n\
Set it to the model your server should run, e.g.\n\
  model = \"mlx-community/Qwen2.5-0.5B-Instruct-4bit\"   (MLX)\n\
  model = \"qwen2.5:0.5b\"                                (Ollama)\n\n\
Run `memo config --path` to locate the file, or `memo --setup` to reconfigure."
                    .to_string(),
            );
            return;
        }
        // If the managed server failed to start at launch, the backend isn't ready
        // (usually setup was skipped, or `python3` on PATH lacks mlx-lm). Show the
        // ACTUAL failure (reason + log tail) alongside the setup guidance, rather
        // than sending a request that is guaranteed to fail.
        if let Some(detail) = self.server_start_error.clone() {
            self.modal = Modal::SetupNeeded(self.setup_needed_message_with_detail(&detail));
            return;
        }
        // Refine whatever is currently in the editor (original, or an already-refined
        // draft being iterated on). The result always becomes the refined version.
        self.sync_active();
        let source = self.active_content();
        if source.trim().is_empty() {
            self.set_status("Nothing to refine — the note is empty.");
            return;
        }
        // On-demand mode: spin the server up now (no-op when it is already running
        // or managed eagerly). A launch failure aborts the refine with an error.
        if let Err(e) = self.ensure_server_started() {
            self.modal = Modal::SetupNeeded(self.setup_needed_message_with_detail(&format!("{e:#}")));
            return;
        }
        // When we manage the server lazily, the model may still be loading, so wait
        // for its port to come up before sending. An already-running server (eager
        // mode, or one we don't manage) fails fast with no wait.
        let wait_ready = if self.cfg.server_on_demand && self.cfg.auto_start_server {
            Duration::from_secs(self.cfg.request_timeout_secs)
        } else {
            Duration::ZERO
        };
        self.refine_rx = Some(llm::spawn_refine(&self.cfg, prompt, source, wait_ready));
        self.refine_status = RefineStatus::Refining;
        self.spinner_frame = 0;
        // Clear any stale status (eager mode behaves as before). In on-demand mode
        // we keep the "loading the model…" hint ensure_server_started may have set.
        if !self.cfg.server_on_demand {
            self.status.clear();
        }
    }

    fn delete_selected(&mut self) {
        let Some(note) = self.selected_note() else {
            return;
        };
        let id = note.meta.id.clone();
        let result = self.store.delete(&id);
        self.refresh();
        match result {
            Ok(()) => self.set_status("Note deleted"),
            Err(e) => self.modal = Modal::Error(format!("Couldn't delete the note:\n\n{e:#}")),
        }
    }

    // ---- folders -----------------------------------------------------------

    /// Open the selected tile: enter a folder, or open a note in the editor.
    fn open_or_enter(&mut self) {
        match self.items.get(self.selected) {
            Some(ListItem::Folder(i)) => {
                let id = self.folders[*i].id.clone();
                self.enter_folder(id);
            }
            Some(ListItem::Note(_)) => self.open_selected(),
            None => {}
        }
    }

    fn enter_folder(&mut self, id: String) {
        self.current_folder = Some(id);
        self.selected = 0;
        self.search_query.clear();
        self.focus = Focus::Tiles;
        self.rebuild_items();
    }

    /// Return from a folder view to the top level.
    fn leave_folder(&mut self) {
        self.current_folder = None;
        self.selected = 0;
        self.search_query.clear();
        self.rebuild_items();
    }

    /// Dismiss the search: drop the query and any filtering, and return the
    /// keyboard to the tiles. Safe to call when no search is active.
    fn exit_search(&mut self) {
        self.search_query.clear();
        self.rebuild_items();
        self.focus = Focus::Tiles;
    }

    fn create_folder(&mut self, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            self.set_status("Folder needs a name");
            return;
        }
        self.folders.push(Folder::new(title.to_string()));
        if let Err(e) = self.store.save_folders(&self.folders) {
            self.modal = Modal::Error(format!("Couldn't save the folder:\n\n{e:#}"));
            return;
        }
        self.rebuild_items();
        self.set_status(format!("Folder “{title}” created"));
    }

    /// File the note with `note_id` into `target` (`None` => top level) and persist.
    fn move_note_to(&mut self, note_id: &str, target: Option<String>) {
        let Some(note) = self.notes.iter().find(|n| n.meta.id == note_id) else {
            return;
        };
        let mut note = note.clone();
        note.meta.folder = target.clone();
        if let Err(e) = self.store.save(&mut note) {
            self.modal = Modal::Error(format!("Couldn't move the note:\n\n{e:#}"));
            return;
        }
        self.refresh();
        let where_to = match target.and_then(|id| self.folder_title(&id)) {
            Some(t) => format!("“{t}”"),
            None => "the top level".to_string(),
        };
        self.set_status(format!("Moved note to {where_to}"));
    }

    /// Delete a folder and return its notes to the top level.
    fn delete_folder(&mut self, id: &str) {
        let note_ids: Vec<String> = self
            .notes
            .iter()
            .filter(|n| n.meta.folder.as_deref() == Some(id))
            .map(|n| n.meta.id.clone())
            .collect();
        for nid in note_ids {
            if let Some(note) = self.notes.iter().find(|n| n.meta.id == nid) {
                let mut note = note.clone();
                note.meta.folder = None;
                let _ = self.store.save(&mut note);
            }
        }
        self.folders.retain(|f| f.id != id);
        if let Err(e) = self.store.save_folders(&self.folders) {
            self.modal = Modal::Error(format!("Couldn't delete the folder:\n\n{e:#}"));
            return;
        }
        if self.current_folder.as_deref() == Some(id) {
            self.current_folder = None;
        }
        self.refresh();
        self.set_status("Folder deleted — its notes moved to the top level");
    }

    fn folder_title(&self, id: &str) -> Option<String> {
        self.folders
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.title.clone())
    }

    // ---- drawer (notes/folders tree) ---------------------------------------

    /// Flatten the folders + notes into the rows the drawer renders. Expanded
    /// folders are followed by their notes (indented); loose notes (no folder, or
    /// a folder id that no longer exists) come last at the top level.
    pub fn drawer_rows(&self) -> Vec<DrawerRow> {
        let valid: HashSet<&str> = self.folders.iter().map(|f| f.id.as_str()).collect();

        // Sort folder indices by effective modified time (newest first), matching
        // the order used in the home screen grid.
        let mut folder_order: Vec<usize> = (0..self.folders.len()).collect();
        folder_order.sort_by_key(|&fi| {
            let folder = &self.folders[fi];
            let t = self
                .notes
                .iter()
                .filter(|n| n.meta.folder.as_deref() == Some(folder.id.as_str()))
                .map(|n| n.meta.modified)
                .max()
                .unwrap_or(folder.created);
            std::cmp::Reverse(t)
        });

        let mut rows = Vec::new();
        for fi in folder_order {
            let folder = &self.folders[fi];
            let expanded = self.expanded.contains(&folder.id);
            rows.push(DrawerRow::Folder {
                index: fi,
                expanded,
                count: self.folder_notes(&folder.id).len(),
            });
            if expanded {
                for (ni, n) in self.notes.iter().enumerate() {
                    if n.meta.folder.as_deref() == Some(folder.id.as_str()) {
                        rows.push(DrawerRow::Note {
                            index: ni,
                            child: true,
                        });
                    }
                }
            }
        }
        for (ni, n) in self.notes.iter().enumerate() {
            let loose = match n.meta.folder.as_deref() {
                Some(fid) => !valid.contains(fid),
                None => true,
            };
            if loose {
                rows.push(DrawerRow::Note {
                    index: ni,
                    child: false,
                });
            }
        }
        rows
    }

    /// Toggle the drawer. Opening it (only ever from the list screen) also gives
    /// it the keyboard focus.
    fn toggle_drawer(&mut self) {
        if self.drawer_open {
            self.close_drawer();
        } else {
            self.drawer_open = true;
            self.focus = Focus::Drawer;
            let rows = self.drawer_rows().len();
            if self.drawer_selected >= rows {
                self.drawer_selected = rows.saturating_sub(1);
            }
        }
    }

    fn close_drawer(&mut self) {
        self.drawer_open = false;
        if self.focus == Focus::Drawer {
            self.focus = Focus::Tiles;
        }
    }

    fn on_key_drawer(&mut self, key: KeyEvent) {
        let rows = self.drawer_rows();
        if rows.is_empty() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('d') => self.close_drawer(),
                KeyCode::Tab => self.focus = Focus::Tiles,
                // No tree to navigate — still run global list commands.
                _ => self.on_key_tiles(key),
            }
            return;
        }
        let max = rows.len() - 1;
        self.drawer_selected = self.drawer_selected.min(max);
        match key.code {
            // `d` is the toggle: in the drawer it always closes (Esc too).
            KeyCode::Char('d') | KeyCode::Esc => self.close_drawer(),
            KeyCode::Tab => self.focus = Focus::Tiles, // keep the drawer open
            // Tree navigation: arrow keys or vim-style j/k/l.
            KeyCode::Down | KeyCode::Char('j') => {
                self.drawer_selected = (self.drawer_selected + 1).min(max);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.drawer_selected = self.drawer_selected.saturating_sub(1);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(DrawerRow::Folder {
                    index,
                    expanded: false,
                    ..
                }) = rows.get(self.drawer_selected)
                {
                    self.expanded.insert(self.folders[*index].id.clone());
                }
            }
            // Left collapses the folder / steps a nested note up to its parent.
            KeyCode::Left => {
                self.drawer_collapse_or_parent(&rows);
            }
            KeyCode::Enter => match rows.get(self.drawer_selected) {
                Some(DrawerRow::Folder {
                    index, expanded, ..
                }) => {
                    let id = self.folders[*index].id.clone();
                    if *expanded {
                        self.expanded.remove(&id);
                    } else {
                        self.expanded.insert(id);
                    }
                }
                Some(DrawerRow::Note { index, .. }) => {
                    let note = self.notes[*index].clone();
                    self.open_note(note);
                }
                None => {}
            },
            // Anything else runs the normal list command so global actions
            // (new note, search, delete, export, quit, …) work with the drawer open.
            _ => self.on_key_tiles(key),
        }
    }

    /// Collapse the selected folder, or step a nested note up to its parent.
    /// Returns whether it did anything (false on a leaf with nowhere to go).
    fn drawer_collapse_or_parent(&mut self, rows: &[DrawerRow]) -> bool {
        match rows.get(self.drawer_selected) {
            Some(DrawerRow::Folder {
                index,
                expanded: true,
                ..
            }) => {
                let id = self.folders[*index].id.clone();
                self.expanded.remove(&id);
                true
            }
            Some(DrawerRow::Note { child: true, .. }) => {
                if let Some(pos) = rows[..self.drawer_selected]
                    .iter()
                    .rposition(|r| matches!(r, DrawerRow::Folder { .. }))
                {
                    self.drawer_selected = pos;
                }
                true
            }
            _ => false,
        }
    }

    fn open_export_modal(&mut self) {
        let title = if self.screen == Screen::Editor {
            self.editing.as_ref().map(|n| n.meta.title.clone())
        } else {
            self.selected_note().map(|n| n.meta.title.clone())
        };
        let Some(title) = title else {
            self.set_status("No note to export");
            return;
        };
        let slug = crate::note::slugify(&title);
        let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let default = dir.join(format!("{slug}.md"));
        self.modal = Modal::Export(default.to_string_lossy().into_owned());
    }

    fn do_export(&mut self, path: &str) {
        let dest = config::expand_tilde(path.trim());
        if dest.exists() {
            self.modal = Modal::ConfirmOverwriteExport(dest.to_string_lossy().into_owned());
            return;
        }
        self.export_to(&dest);
    }

    fn export_to(&mut self, dest: &std::path::Path) {
        let note = if self.screen == Screen::Editor {
            self.editing.clone()
        } else {
            self.selected_note().cloned()
        };
        let Some(note) = note else {
            self.modal = Modal::Error("No note to export".into());
            return;
        };
        let use_refined = self.screen == Screen::Editor && self.editor_view == EditorView::Refined;
        match storage::export(&note, use_refined, dest) {
            Ok(()) => self.modal = Modal::Info(format!("Exported to:\n\n{}", dest.display())),
            Err(e) => self.modal = Modal::Error(format!("Couldn't export the note:\n\n{e:#}")),
        }
    }

    // ---- key handling ------------------------------------------------------

    /// Raw entry point for every key event from the loop (Press/Repeat/Release).
    /// The dictation key (in the editor, no modal open) drives the gesture
    /// recognizer; all other keys go through the normal dispatch on Press — and on
    /// Repeat too, so auto-repeat typing still works when the Kitty protocol turns
    /// held keys into Press+Repeat instead of repeated Press events.
    pub fn on_key_event(&mut self, key: KeyEvent) {
        // Receiving any real Repeat or Release event proves the terminal supports
        // the Kitty keyboard protocol (legacy terminals only ever send Press),
        // regardless of what the startup capability query said.
        if matches!(key.kind, KeyEventKind::Repeat | KeyEventKind::Release) {
            self.gesture.set_release_supported(true);
        }
        // Ctrl+C / Ctrl+Q quit immediately from anywhere — any screen, any modal —
        // matching the near-universal terminal convention. No confirmation prompt:
        // notes are already saved (autosave in the editor, or already on disk in
        // the list), so there's nothing a prompt would protect. Skipped only if
        // the user has rebound dictation to this same combo, so we never steal
        // a key they've deliberately repurposed.
        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && (is_ctrl(&key, 'c') || is_ctrl(&key, 'q'))
            && !self.gesture.matches(&key)
        {
            self.request_quit();
            return;
        }
        if self.screen == Screen::Editor
            && matches!(self.modal, Modal::None)
            && self.gesture.matches(&key)
        {
            let action = self.gesture.on_key(key.kind, Instant::now());
            self.apply_gesture(action);
            return;
        }
        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            self.on_key(key);
        }
    }

    /// Quit immediately, saving first if a note is open. Used by Ctrl+C / Ctrl+Q,
    /// which — unlike `q` — bypass the "Quit memo?" confirmation entirely.
    fn request_quit(&mut self) {
        if self.screen == Screen::Editor {
            if self.is_refining() {
                self.set_status("Refine cancelled");
            }
            self.leave_editor();
        }
        self.should_quit = true;
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if !matches!(self.modal, Modal::None) {
            self.on_key_modal(key);
            return;
        }
        match self.screen {
            Screen::List => self.on_key_list(key),
            Screen::Editor => self.on_key_editor(key),
        }
    }

    /// Insert text from a system-clipboard paste (delivered as one bracketed-paste
    /// event). Routes to whatever currently accepts typed text: an open text-input
    /// modal, the note editor, or the list search bar. Newlines are preserved in
    /// the editor and flattened to spaces in single-line fields.
    pub fn on_paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let one_line = || text.replace(['\r', '\n'], " ");
        match &mut self.modal {
            Modal::NewFolder(buf) | Modal::Export(buf) | Modal::CustomPrompt(buf) => {
                buf.push_str(&one_line());
                return;
            }
            Modal::SymbolPicker { query, sel } => {
                query.push_str(one_line().trim());
                *sel = 0;
                return;
            }
            Modal::CommandPalette { query, sel, .. } => {
                query.push_str(one_line().trim());
                *sel = 0;
                return;
            }
            Modal::TitleEdit { buf, cursor } => {
                let clean = one_line();
                let byte_idx = char_to_byte(buf, *cursor);
                buf.insert_str(byte_idx, &clean);
                *cursor += clean.chars().count();
                return;
            }
            Modal::None => {}
            // Confirmation / help / move modals don't take typed text.
            _ => return,
        }

        match self.screen {
            Screen::Editor => {
                if self.textarea.insert_str(&text) {
                    self.dirty = true;
                    self.last_edit = Some(Instant::now());
                }
            }
            Screen::List => {
                if matches!(self.focus, Focus::Search) {
                    self.search_query.push_str(one_line().trim());
                    self.rebuild_items();
                }
            }
        }
    }

    // ---- dictation ---------------------------------------------------------

    /// Spawn the dictation worker on first use (lazy, so the model isn't loaded
    /// unless dictation is actually triggered).
    fn ensure_dictation(&mut self) {
        if self.dictation_tx.is_none() {
            let (tx, rx, handle) = dictation::spawn(&self.cfg);
            self.dictation_tx = Some(tx);
            self.dictation_rx = Some(rx);
            self.dictation_handle = Some(handle);
        }
    }

    fn apply_gesture(&mut self, action: Option<GestureAction>) {
        let Some(action) = action else { return };
        self.ensure_dictation();
        let cmd = match action {
            GestureAction::StartPushToTalk => DictationCmd::StartPushToTalk,
            GestureAction::StopPushToTalk => DictationCmd::StopPushToTalk,
            GestureAction::ToggleLive => DictationCmd::ToggleLive,
        };
        if let Some(tx) = &self.dictation_tx {
            let _ = tx.send(cmd);
        }
    }

    /// Stop any in-progress dictation (e.g. on leaving the editor or quitting).
    fn stop_dictation(&mut self) {
        if let Some(tx) = &self.dictation_tx {
            let _ = tx.send(DictationCmd::Stop);
        }
        self.gesture.reset();
        self.dictation_status = DictationStatus::Idle;
        self.dictation_level = 0.0;
    }

    /// Drain transcription results and insert them into the editor.
    fn poll_dictation(&mut self) {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.dictation_rx {
            loop {
                match rx.try_recv() {
                    Ok(m) => msgs.push(m),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.dictation_rx = None;
            self.dictation_tx = None;
            // Thread already exited (it disconnected), so the join is instant.
            if let Some(h) = self.dictation_handle.take() {
                let _ = h.join();
            }
            self.dictation_status = DictationStatus::Idle;
        }
        for m in msgs {
            match m {
                DictationMsg::Text(t) => {
                    if self.screen == Screen::Editor {
                        self.insert_dictated(&t);
                    }
                }
                DictationMsg::Status(s) => {
                    // Flash a transient "ready" once, on Preparing/Loading → Ready.
                    match s {
                        DictationStatus::Preparing | DictationStatus::Loading => {
                            self.dictation_loading = true;
                        }
                        DictationStatus::Ready if self.dictation_loading => {
                            self.dictation_loading = false;
                            self.set_status("🎤 Dictation ready ✓");
                        }
                        _ => self.dictation_loading = false,
                    }
                    // Capture stopped (not listening): collapse the level meter so
                    // a stale peak doesn't linger on the cursor.
                    if !matches!(s, DictationStatus::Listening | DictationStatus::Live) {
                        self.dictation_level = 0.0;
                    }
                    // Live mode ends on a single press, so tell the gesture
                    // recognizer when a live session is active.
                    self.gesture.set_live_active(s == DictationStatus::Live);
                    self.dictation_status = s;
                }
                DictationMsg::Level(l) => {
                    // Instant attack: jump up to a new peak, let `on_tick` decay it.
                    self.dictation_level = self.dictation_level.max(normalize_level(l));
                }
                DictationMsg::Error(e) => self.set_status(format!("Dictation failed: {e}")),
            }
        }
    }

    /// Spawn the dictation worker and prefetch the speech model at app startup.
    /// If the model is missing, the worker downloads it and emits Preparing so
    /// the editor footer shows a spinner. If already on disk it loads silently.
    /// Either way the model is ready before the user's first dictation.
    pub fn prefetch_dictation(&mut self) {
        self.ensure_dictation();
        if let Some(tx) = &self.dictation_tx {
            let _ = tx.send(DictationCmd::Prefetch);
        }
    }

    /// Signal the dictation worker to stop and wait for it to exit. Must be
    /// called before process exit when the model has been loaded: whisper.cpp's
    /// Metal backend asserts during atexit cleanup if the WhisperContext is still
    /// alive when the C++ destructors run.
    pub fn join_dictation_thread(&mut self) {
        // Drop the sender first — this signals the worker to exit its run loop.
        self.dictation_tx = None;
        self.dictation_rx = None;
        if let Some(handle) = self.dictation_handle.take() {
            let _ = handle.join();
        }
    }

    /// Preload the speech model from disk on entering the editor, so the first
    /// dictation is instant. Loads only what's already present (startup's
    /// `prefetch_dictation` is what fetches it); a cheap no-op once it's loaded.
    fn warmup_dictation(&mut self) {
        self.ensure_dictation();
        if let Some(tx) = &self.dictation_tx {
            let _ = tx.send(DictationCmd::Warmup);
        }
    }

    /// Insert recognized speech at the cursor, joining onto existing text with a
    /// single space when needed. Marks the buffer dirty so autosave persists it.
    fn insert_dictated(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let needs_space = self
            .char_before_cursor()
            .map(|c| !c.is_whitespace())
            .unwrap_or(false);
        let payload = if needs_space {
            format!(" {text}")
        } else {
            text.to_string()
        };
        if self.textarea.insert_str(&payload) {
            self.dirty = true;
            self.last_edit = Some(Instant::now());
        }
    }

    /// The character immediately before the cursor, or `None` at the very start.
    fn char_before_cursor(&self) -> Option<char> {
        let (row, col) = self.textarea.cursor();
        if col == 0 {
            // Start of a line: the preceding char is a newline unless line 0.
            return if row == 0 { None } else { Some('\n') };
        }
        self.textarea
            .lines()
            .get(row)
            .and_then(|line| line.chars().nth(col - 1))
    }

    fn on_key_list(&mut self, key: KeyEvent) {
        // Ctrl+F creates a folder from anywhere in the list.
        if is_ctrl(&key, 'f') {
            self.modal = Modal::NewFolder(String::new());
            return;
        }
        match self.focus {
            Focus::Drawer => self.on_key_drawer(key),
            Focus::Search => match key.code {
                // Esc or `/` immediately dismisses search: clear the query and
                // its filtering, and hand the keyboard back to the tiles.
                KeyCode::Esc | KeyCode::Char('/') => self.exit_search(),
                // A single result is unambiguous, so Enter opens it straight from
                // the search bar. With more than one match nothing is highlighted
                // yet (see `draw_tiles`), so Enter instead hands the keyboard to
                // the grid so arrow keys can pick one; Esc from there comes back
                // here rather than dismissing the search outright.
                KeyCode::Enter => {
                    if self.items.len() > 1 {
                        self.focus = Focus::Tiles;
                    } else {
                        self.open_or_enter();
                    }
                }
                KeyCode::Backspace => {
                    self.search_query.pop();
                    self.rebuild_items();
                }
                KeyCode::Char(c) => {
                    self.search_query.push(c);
                    self.rebuild_items();
                }
                _ => {}
            },
            Focus::Tiles => self.on_key_tiles(key),
        }
    }

    /// Command handling for the main tile grid. Factored out of `on_key_list` so
    /// the drawer can delegate here: any key the drawer doesn't use for tree
    /// navigation runs the normal list command, so actions like `n`, `/`, `d`,
    /// and `x` keep working while the drawer is open.
    fn on_key_tiles(&mut self, key: KeyEvent) {
        if is_ctrl(&key, 'e') {
            self.open_export_modal();
            return;
        }
        if is_ctrl(&key, 'h') {
            self.modal = Modal::Help;
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.modal = Modal::ConfirmQuit,
            // Esc backs out one step at a time: from the grid it first hands
            // the keyboard back to the search bar (an active search is still
            // showing, query intact) rather than dismissing outright — a second
            // Esc from the search bar itself is what clears the query. With no
            // search active it backs out of a folder, then prompts to quit.
            KeyCode::Esc => {
                if !self.search_query.is_empty() {
                    self.focus = Focus::Search;
                } else if self.current_folder.is_some() {
                    self.leave_folder();
                } else {
                    self.modal = Modal::ConfirmQuit;
                }
            }
            // d toggles the notes/folders drawer (and focuses it).
            KeyCode::Char('d') => self.toggle_drawer(),
            // Tab moves into an already-open drawer without closing it.
            KeyCode::Tab if self.drawer_open => self.focus = Focus::Drawer,
            KeyCode::Char('n') => self.new_note(),
            KeyCode::Char('o') | KeyCode::Enter => self.open_or_enter(),
            KeyCode::Char('m') => self.open_move_modal(),
            KeyCode::Char('/') => self.focus = Focus::Search,
            KeyCode::Char('x') => {
                if self.selected_note().is_some() {
                    self.modal = Modal::ConfirmDelete;
                } else if let Some(folder) = self.selected_folder() {
                    self.modal = Modal::ConfirmDeleteFolder(folder.id.clone());
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection(self.list_columns as isize)
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection(-(self.list_columns as isize))
            }
            KeyCode::Left => self.move_selection(-1),
            KeyCode::Char('l') | KeyCode::Right => self.move_selection(1),
            _ => {}
        }
    }

    /// Open the "move to folder" picker for the selected note, preselecting its
    /// current folder.
    fn open_move_modal(&mut self) {
        let Some(note) = self.selected_note() else {
            return;
        };
        let note_id = note.meta.id.clone();
        let sel = match note.meta.folder.as_deref() {
            Some(fid) => self
                .folders
                .iter()
                .position(|f| f.id == fid)
                .map(|i| i + 1)
                .unwrap_or(0),
            None => 0,
        };
        self.modal = Modal::MoveNote { note_id, sel };
    }

    fn on_key_editor(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            // Esc must always be able to leave the editor — it's the only exit.
            // If a refine is in flight, cancel it: `leave_editor` calls
            // `reset_refine_state`, which drops the receiver so any answer that
            // arrives later lands on a closed channel and is harmlessly ignored
            // by `poll_refine` (which sees `refine_rx == None`).
            if self.is_refining() {
                self.set_status("Refine cancelled");
            }
            self.leave_editor();
            return;
        }
        if is_ctrl(&key, 's') {
            let r = self.save_editing();
            match r {
                Ok(()) => self.set_status("Saved ✓"),
                Err(e) => self.modal = Modal::Error(format!("{e:#}")),
            }
            return;
        }
        if is_ctrl(&key, 'r') {
            self.start_refine();
            return;
        }
        if is_ctrl(&key, 'p') {
            if !self.is_refining() {
                self.modal = Modal::CustomPrompt(String::new());
            }
            return;
        }
        if is_ctrl(&key, 't') {
            self.open_title_edit();
            return;
        }
        if is_ctrl(&key, 'e') {
            self.open_export_modal();
            return;
        }
        if is_ctrl(&key, 'm') {
            self.modal = Modal::SymbolPicker {
                query: String::new(),
                sel: 0,
            };
            return;
        }
        if is_ctrl(&key, 'h') {
            self.modal = Modal::Help;
            return;
        }
        if key.code == KeyCode::Tab {
            self.toggle_view();
            return;
        }
        if self
            .palette_binding
            .is_some_and(|b| config::key_matches(key.code, key.modifiers, &b))
        {
            self.modal = Modal::CommandPalette {
                query: String::new(),
                sel: 0,
                origin: PaletteOrigin::Key,
            };
            return;
        }
        if self
            .checkbox_binding
            .is_some_and(|b| config::key_matches(key.code, key.modifiers, &b))
        {
            if !self.toggle_checkbox() {
                self.set_status("Not a to-do line");
            }
            return;
        }
        // Typing "/" at the start of a line (only whitespace before the cursor)
        // opens the command palette. Anywhere else "/" stays a literal
        // character, so URLs, dates, and paths never trigger it.
        if key.code == KeyCode::Char('/')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.cursor_at_line_indent()
        {
            self.modal = Modal::CommandPalette {
                query: String::new(),
                sel: 0,
                origin: PaletteOrigin::Slash,
            };
            return;
        }

        // Down arrow on the last line normally does nothing (there's no line
        // below yet). Instead, open a new line and move onto it — the same
        // result as End then Enter, without needing either step first.
        if key.code == KeyCode::Down
            && key.modifiers == KeyModifiers::NONE
            && key.kind == KeyEventKind::Press
        {
            let (row, _col) = self.textarea.cursor();
            let at_last_line = row + 1 == self.textarea.lines().len();
            let last_line_nonempty = at_last_line && !self.textarea.lines()[row].is_empty();
            if last_line_nonempty {
                self.textarea.move_cursor(CursorMove::End);
                self.textarea.insert_newline();
                self.dirty = true;
                self.last_edit = Some(Instant::now());
                return;
            }
        }

        // Both the original and refined views are editable. Track edits for autosave.
        if self.textarea.input(key) {
            self.dirty = true;
            self.last_edit = Some(Instant::now());
        }
    }

    /// True when every character before the cursor on the current line is
    /// whitespace (including an empty line). Used to decide whether a typed
    /// `/` should open the command palette.
    fn cursor_at_line_indent(&self) -> bool {
        let (row, col) = self.textarea.cursor();
        self.textarea
            .lines()
            .get(row)
            .map(|line| line.chars().take(col).all(char::is_whitespace))
            .unwrap_or(false)
    }

    /// Flip `[ ]` <-> `[x]` (case-insensitive) on the cursor's line. Returns
    /// `false` if the line isn't a recognizable to-do item.
    fn toggle_checkbox(&mut self) -> bool {
        let (row, col) = self.textarea.cursor();
        let Some(line) = self.textarea.lines().get(row) else {
            return false;
        };
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || !matches!(chars[i], '-' | '*' | '+') {
            return false;
        }
        i += 1;
        if i >= chars.len() || chars[i] != ' ' {
            return false;
        }
        // Skip any further whitespace after the bullet (e.g. "-  [ ]" with two
        // spaces is valid Markdown), mirroring the leading-indent skip above.
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i + 2 >= chars.len() || chars[i] != '[' || chars[i + 2] != ']' {
            return false;
        }
        let mark = chars[i + 1];
        let new_mark = match mark {
            ' ' => 'x',
            'x' | 'X' => ' ',
            _ => return false,
        };
        let bracket_col = i + 1;

        self.textarea
            .move_cursor(CursorMove::Jump(row as u16, bracket_col as u16));
        // Two separate undo-history entries, so one Ctrl+Z only half-undoes a
        // toggle. Acceptable: tui-textarea has no combined replace op.
        self.textarea.delete_next_char();
        self.textarea.insert_char(new_mark);
        self.textarea
            .move_cursor(CursorMove::Jump(row as u16, col as u16));

        self.dirty = true;
        self.last_edit = Some(Instant::now());
        true
    }

    fn on_key_modal(&mut self, key: KeyEvent) {
        // Take ownership so we can freely call &mut self methods inside the arms.
        match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::Help | Modal::Error(_) | Modal::Info(_) | Modal::SetupNeeded(_) | Modal::None => {
            }
            Modal::ConfirmQuit => {
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                    self.should_quit = true;
                }
            }
            Modal::ConfirmDelete => {
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                    self.delete_selected();
                }
            }
            Modal::ConfirmDeleteFolder(id) => {
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                    self.delete_folder(&id);
                }
            }
            Modal::ConfirmOverwriteExport(path) => {
                if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
                    let dest = std::path::PathBuf::from(path);
                    self.export_to(&dest);
                }
            }
            Modal::NewFolder(mut buf) => match key.code {
                KeyCode::Enter => self.create_folder(&buf),
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    buf.pop();
                    self.modal = Modal::NewFolder(buf);
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    self.modal = Modal::NewFolder(buf);
                }
                _ => self.modal = Modal::NewFolder(buf),
            },
            Modal::MoveNote { note_id, sel } => {
                // Rows: 0 = top level, then one per folder.
                let max = self.folders.len(); // last valid index
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        let sel = sel.saturating_sub(1);
                        self.modal = Modal::MoveNote { note_id, sel };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        let sel = (sel + 1).min(max);
                        self.modal = Modal::MoveNote { note_id, sel };
                    }
                    KeyCode::Enter => {
                        let target = if sel == 0 {
                            None
                        } else {
                            self.folders.get(sel - 1).map(|f| f.id.clone())
                        };
                        self.move_note_to(&note_id, target);
                    }
                    KeyCode::Esc => {}
                    _ => self.modal = Modal::MoveNote { note_id, sel },
                }
            }
            Modal::TitleEdit {
                mut buf,
                mut cursor,
            } => match key.code {
                KeyCode::Enter => {
                    let t = buf.trim().to_string();
                    if let Some(note) = self.editing.as_mut() {
                        if t.is_empty() {
                            note.meta.title = "Untitled Note".to_string();
                            note.meta.title_custom = false;
                        } else {
                            note.meta.title = t;
                            note.meta.title_custom = true;
                        }
                    }
                    self.dirty = true;
                    let _ = self.save_editing();
                    self.set_status("Title updated");
                }
                KeyCode::Esc => {}
                KeyCode::Left => {
                    cursor = cursor.saturating_sub(1);
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                KeyCode::Right => {
                    if cursor < buf.chars().count() {
                        cursor += 1;
                    }
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                KeyCode::Home => {
                    self.modal = Modal::TitleEdit { buf, cursor: 0 };
                }
                KeyCode::End => {
                    let cursor = buf.chars().count();
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                KeyCode::Backspace => {
                    if cursor > 0 {
                        let byte_idx = char_to_byte(&buf, cursor - 1);
                        buf.remove(byte_idx);
                        cursor -= 1;
                    }
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                KeyCode::Delete => {
                    if cursor < buf.chars().count() {
                        let byte_idx = char_to_byte(&buf, cursor);
                        buf.remove(byte_idx);
                    }
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let byte_idx = char_to_byte(&buf, cursor);
                    buf.insert(byte_idx, c);
                    cursor += 1;
                    self.modal = Modal::TitleEdit { buf, cursor };
                }
                _ => self.modal = Modal::TitleEdit { buf, cursor },
            },
            Modal::Export(mut buf) => match key.code {
                KeyCode::Enter => self.do_export(&buf),
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    buf.pop();
                    self.modal = Modal::Export(buf);
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    self.modal = Modal::Export(buf);
                }
                _ => self.modal = Modal::Export(buf),
            },
            Modal::CustomPrompt(mut buf) => match key.code {
                KeyCode::Enter => {
                    let prompt = buf.trim().to_string();
                    if !prompt.is_empty() {
                        self.start_refine_custom(prompt);
                    }
                }
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    buf.pop();
                    self.modal = Modal::CustomPrompt(buf);
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    self.modal = Modal::CustomPrompt(buf);
                }
                _ => self.modal = Modal::CustomPrompt(buf),
            },
            Modal::SymbolPicker { query, sel } => {
                let filtered = filter_symbols(&query);
                let max = filtered.len().saturating_sub(1);
                match key.code {
                    KeyCode::Enter => {
                        if let Some(&(ch, _)) = filtered.get(sel) {
                            let s = ch.to_string();
                            if self.textarea.insert_str(&s) {
                                self.dirty = true;
                                self.last_edit = Some(Instant::now());
                            }
                        }
                        // modal closes (stays Modal::None)
                    }
                    KeyCode::Esc => {}
                    KeyCode::Up => {
                        let sel = sel.saturating_sub(1);
                        self.modal = Modal::SymbolPicker { query, sel };
                    }
                    KeyCode::Down => {
                        let sel = (sel + 1).min(max);
                        self.modal = Modal::SymbolPicker { query, sel };
                    }
                    KeyCode::Backspace => {
                        let mut q = query;
                        q.pop();
                        self.modal = Modal::SymbolPicker { query: q, sel: 0 };
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        let mut q = query;
                        q.push(c);
                        self.modal = Modal::SymbolPicker { query: q, sel: 0 };
                    }
                    _ => self.modal = Modal::SymbolPicker { query, sel },
                }
            }
            Modal::CommandPalette { query, sel, origin } => {
                let filtered = filter_blocks(&query);
                let max = filtered.len().saturating_sub(1);
                match key.code {
                    KeyCode::Enter => {
                        match filtered.get(sel) {
                            Some(block) => match block.action {
                                BlockAction::Insert => {
                                    if self.textarea.insert_str(block.template) {
                                        self.dirty = true;
                                        self.last_edit = Some(Instant::now());
                                    }
                                    for _ in 0..block.back {
                                        self.textarea.move_cursor(CursorMove::Back);
                                    }
                                }
                                BlockAction::EditTitle => self.open_title_edit(),
                                BlockAction::Refine => self.start_refine(),
                            },
                            // No matches: don't silently discard what was typed.
                            None => self.restore_palette_query(&query, origin),
                        }
                        // modal closes (stays Modal::None) unless the action above
                        // opened a different one (e.g. EditTitle)
                    }
                    KeyCode::Esc => {
                        self.restore_palette_query(&query, origin);
                        // modal closes (stays Modal::None)
                    }
                    KeyCode::Up => {
                        let sel = sel.saturating_sub(1);
                        self.modal = Modal::CommandPalette { query, sel, origin };
                    }
                    KeyCode::Down => {
                        let sel = (sel + 1).min(max);
                        self.modal = Modal::CommandPalette { query, sel, origin };
                    }
                    KeyCode::Backspace if query.is_empty() && origin == PaletteOrigin::Slash => {
                        // Un-type the "/" that opened the palette: leave nothing behind.
                    }
                    KeyCode::Backspace => {
                        let mut q = query;
                        q.pop();
                        self.modal = Modal::CommandPalette {
                            query: q,
                            sel: 0,
                            origin,
                        };
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        let mut q = query;
                        q.push(c);
                        self.modal = Modal::CommandPalette {
                            query: q,
                            sel: 0,
                            origin,
                        };
                    }
                    _ => self.modal = Modal::CommandPalette { query, sel, origin },
                }
            }
        }
    }
}

fn is_ctrl(key: &KeyEvent, c: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&c))
}

/// Map a raw mic RMS to a [0, 1] meter level. A square-root curve gives quiet
/// speech a visible share of the travel (RMS is tiny for normal voice) while
/// loud peaks saturate at the top.
fn normalize_level(rms: f32) -> f32 {
    (rms / LEVEL_FULL_SCALE).clamp(0.0, 1.0).sqrt()
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

// ---- dictation gesture recognizer -----------------------------------------

/// Kitty mode: a key held longer than this starts push-to-talk; shorter presses
/// count toward a double-press.
const HOLD_THRESHOLD: Duration = Duration::from_millis(300);
/// Max gap between the two presses of a double-press (both modes).
const DOUBLE_PRESS_WINDOW: Duration = Duration::from_millis(450);
/// Fallback only: presses this close together are an auto-repeat burst (a held
/// key), not two distinct taps.
const AUTOREPEAT_GAP: Duration = Duration::from_millis(140);
/// Fallback only: after a candidate second tap, wait this long with no further
/// press to be sure it wasn't the first beat of an auto-repeat burst (a hold).
const TAP_CONFIRM: Duration = Duration::from_millis(180);
/// Fallback only: once presses stop arriving for this long, the key is released.
const REPEAT_TIMEOUT: Duration = Duration::from_millis(450);

/// The three dictation gestures recognized on the configured key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureAction {
    StartPushToTalk,
    StopPushToTalk,
    ToggleLive,
}

/// Recognizes hold (push-to-talk) and double-press (toggle live listening) on the
/// dictation key from key events plus periodic ticks. Two code paths, chosen by
/// whether the terminal reports key releases:
///
/// - **Kitty keyboard protocol** (release events available, e.g. Ghostty): exact.
///   A second press within [`DOUBLE_PRESS_WINDOW`] toggles live; otherwise a press
///   held past [`HOLD_THRESHOLD`] starts push-to-talk and the release stops it.
///
/// - **Fallback** (no releases, e.g. macOS Terminal, tmux): only Press events
///   arrive and a held key auto-repeats, so we classify by timing. Presses within
///   [`AUTOREPEAT_GAP`] are an auto-repeat burst (a hold → push-to-talk, with the
///   release inferred from a [`REPEAT_TIMEOUT`] gap), while two *isolated* presses
///   with no following burst are a double-press (confirmed after [`TAP_CONFIRM`],
///   which lets a real hold's burst cancel a false positive first).
struct GestureState {
    binding: (KeyCode, KeyModifiers),
    release_supported: bool,
    /// A live-listening session is active (kept in sync with the worker). While
    /// live, a single press ends the session.
    live: bool,
    down: bool,
    down_since: Option<Instant>,
    /// Time of the most recent press (and, in Kitty mode, repeat).
    last_signal: Option<Instant>,
    /// Push-to-talk is currently active.
    ptt: bool,
    /// This key-down already fired a double-press toggle, so it must not also
    /// start push-to-talk.
    consumed: bool,
    /// Kitty mode: down-edge of the previous press, for double-press detection.
    prev_press: Option<Instant>,
    /// Kitty mode: at least one Repeat event has arrived during this key-down.
    /// A terminal that reports releases also reports repeats while a key is held,
    /// so once repeats have been seen their absence means the key is no longer
    /// held — used to recover if the Release event itself is dropped.
    seen_repeat: bool,
    /// Fallback: an isolated press awaiting a possible second (double) press.
    pending_tap: Option<Instant>,
    /// Fallback: a candidate second tap, toggled to live once [`TAP_CONFIRM`]
    /// passes with no auto-repeat burst.
    double_candidate: Option<Instant>,
}

impl GestureState {
    fn new(binding: (KeyCode, KeyModifiers), release_supported: bool) -> Self {
        GestureState {
            binding,
            release_supported,
            live: false,
            down: false,
            down_since: None,
            last_signal: None,
            ptt: false,
            consumed: false,
            prev_press: None,
            seen_repeat: false,
            pending_tap: None,
            double_candidate: None,
        }
    }

    /// The capability query can wrongly answer "no" on a terminal that does
    /// report releases, so support may be proven (by the first real Repeat or
    /// Release event) in the middle of a gesture that started on the fallback
    /// path. Migrate the in-flight episode so that first gesture still lands:
    /// an un-partnered tap becomes the Kitty double-press anchor, and a key
    /// believed down gets its down edge so the hold threshold can fire.
    fn set_release_supported(&mut self, supported: bool) {
        if supported && !self.release_supported {
            if self.prev_press.is_none() {
                self.prev_press = self.pending_tap;
            }
            if self.down && self.down_since.is_none() {
                self.down_since = self.last_signal;
            }
            self.pending_tap = None;
            self.double_candidate = None;
        }
        self.release_supported = supported;
    }

    /// Sync whether a live session is active. Entering live clears any lingering
    /// key episode so the next press is read cleanly as the "stop" press.
    fn set_live_active(&mut self, live: bool) {
        if live && !self.live {
            self.clear_episode();
        }
        self.live = live;
    }

    fn matches(&self, key: &KeyEvent) -> bool {
        config::key_matches(key.code, key.modifiers, &self.binding)
    }

    fn clear_episode(&mut self) {
        self.down = false;
        self.down_since = None;
        self.ptt = false;
        self.consumed = false;
        self.prev_press = None;
        self.seen_repeat = false;
        self.pending_tap = None;
        self.double_candidate = None;
    }

    /// Reset to idle (e.g. when leaving the editor); emits no actions.
    fn reset(&mut self) {
        self.clear_episode();
        self.last_signal = None;
        self.live = false;
    }

    fn on_key(&mut self, kind: KeyEventKind, now: Instant) -> Option<GestureAction> {
        // Repeat/Release events only occur under the Kitty protocol — receiving
        // one on the dictation key itself proves support (and migrates any
        // episode started on the fallback path), even if no other key has been
        // pressed since launch and the capability query said "no".
        if matches!(kind, KeyEventKind::Repeat | KeyEventKind::Release) {
            self.set_release_supported(true);
        }
        match kind {
            // While live, a single press ends the session (takes precedence).
            KeyEventKind::Press if self.live => self.on_press_live_stop(now),
            KeyEventKind::Press if self.release_supported => self.on_press_kitty(now),
            KeyEventKind::Press => self.on_press_fallback(now),
            KeyEventKind::Repeat => {
                // A Repeat proves the key is physically held *right now* — even
                // if the press arrived on the fallback path and was timed out
                // there (a slow OS initial-repeat delay outlasts REPEAT_TIMEOUT)
                // or its Release was dropped. Restore the down state so the
                // hold-threshold tick can start push-to-talk, dating the hold
                // from the original press (`last_signal` before this repeat).
                if !self.down {
                    self.down = true;
                    self.down_since = self.down_since.or(self.last_signal).or(Some(now));
                }
                self.last_signal = Some(now);
                self.seen_repeat = true;
                None
            }
            KeyEventKind::Release => self.on_release_kitty(now),
        }
    }

    /// While a live session is active, the first press ends it (later auto-repeat
    /// presses of the same key-hold are ignored).
    fn on_press_live_stop(&mut self, now: Instant) -> Option<GestureAction> {
        self.last_signal = Some(now);
        if self.down {
            return None;
        }
        // Optimistically clear `live` so a fast follow-up press can't race the
        // worker's status update and toggle live straight back on.
        self.live = false;
        self.down = true;
        self.down_since = Some(now);
        self.consumed = true;
        self.ptt = false;
        self.prev_press = None;
        self.pending_tap = None;
        self.double_candidate = None;
        Some(GestureAction::ToggleLive)
    }

    fn on_tick(&mut self, now: Instant) -> Option<GestureAction> {
        if self.release_supported {
            self.on_tick_kitty(now)
        } else {
            self.on_tick_fallback(now)
        }
    }

    // --- Kitty protocol path (exact: real press/release edges) --------------

    fn on_press_kitty(&mut self, now: Instant) -> Option<GestureAction> {
        let gap = self.last_signal.map(|t| now.duration_since(t));
        self.last_signal = Some(now);
        if self.down {
            // A held key streams Repeat events, not Press, so a fresh Press while
            // we still think the key is down means either the previous Release was
            // dropped (a terminal multiplexer like tmux/screen often doesn't
            // forward key-up; macOS eats the F5 key-up for its own Dictation) or
            // the terminal claimed Kitty support but actually delivers legacy
            // auto-repeat (a stream of Presses with no Repeat/Release at all).
            if self.seen_repeat {
                // A genuine hold streaming Repeats; a stray Press changes nothing.
                return None;
            }
            // Presses at auto-repeat cadence are a legacy-style held key: treat
            // them as repeats so the hold starts push-to-talk (once) instead of
            // firing ToggleLive on every burst press, and so the repeat-gap
            // safety net in `on_tick` ends the hold when the presses stop.
            // With push-to-talk already running (started by the hold-threshold
            // tick), accept the wider REPEAT_TIMEOUT: the *first* auto-repeat
            // press lags by the OS initial delay, which can exceed AUTOREPEAT_GAP,
            // and cutting the hold there would split the recording.
            let repeat_cadence = if self.ptt {
                REPEAT_TIMEOUT
            } else {
                AUTOREPEAT_GAP
            };
            if gap.is_some_and(|g| g <= repeat_cadence) {
                self.seen_repeat = true;
                if !self.ptt && !self.consumed {
                    self.ptt = true;
                    self.prev_press = None;
                    return Some(GestureAction::StartPushToTalk);
                }
                return None;
            }
            if self.ptt {
                // An isolated Press long after the hold began: the hold was a
                // phantom — its Release was swallowed before any repeat arrived
                // (a quick tap misread as a hold). End it so dictation can't
                // stay stuck recording, and let this press open a fresh episode.
                self.ptt = false;
                self.consumed = false;
                self.seen_repeat = false;
                self.down_since = Some(now);
                self.prev_press = Some(now);
                return Some(GestureAction::StopPushToTalk);
            }
            // A quick tap whose Release was dropped and that never auto-repeated:
            // recover and read this as a fresh press — otherwise the second tap
            // of a double-press is swallowed and live can never be toggled (and
            // the lone first tap is misread as a stuck push-to-talk).
            self.down = false;
        }
        self.seen_repeat = false; // fresh key-down episode
        // A second press soon after the previous one is a double-press.
        if let Some(prev) = self.prev_press {
            if now.duration_since(prev) <= DOUBLE_PRESS_WINDOW {
                self.prev_press = None;
                self.down = true;
                self.down_since = Some(now);
                self.ptt = false;
                self.consumed = true;
                return Some(GestureAction::ToggleLive);
            }
        }
        self.prev_press = Some(now);
        self.down = true;
        self.down_since = Some(now);
        self.ptt = false;
        self.consumed = false;
        None
    }

    fn on_release_kitty(&mut self, now: Instant) -> Option<GestureAction> {
        self.last_signal = Some(now);
        if !self.down {
            return None;
        }
        let was_ptt = self.ptt;
        self.down = false;
        self.down_since = None;
        self.ptt = false;
        self.consumed = false;
        // `prev_press` is kept so a quick following press is a double-press.
        was_ptt.then_some(GestureAction::StopPushToTalk)
    }

    fn on_tick_kitty(&mut self, now: Instant) -> Option<GestureAction> {
        if self.down
            && !self.ptt
            && !self.consumed
            && self
                .down_since
                .is_some_and(|t| now.duration_since(t) >= HOLD_THRESHOLD)
        {
            self.ptt = true;
            self.prev_press = None;
            return Some(GestureAction::StartPushToTalk);
        }
        // Safety net: while push-to-talk is held, the terminal streams Repeat
        // events. Once they stop arriving the key has been let go — normally the
        // Release event ends the hold, but if that release is swallowed (e.g.
        // macOS intercepts the F5 key-up for its own Dictation), the hold would
        // otherwise stay stuck recording forever. Infer the release from the
        // repeat gap, but only after at least one repeat (so a held key whose
        // first auto-repeat hasn't landed yet isn't cut off prematurely).
        if self.ptt
            && self.seen_repeat
            && self
                .last_signal
                .is_some_and(|t| now.duration_since(t) >= REPEAT_TIMEOUT)
        {
            self.down = false;
            self.down_since = None;
            self.ptt = false;
            self.consumed = false;
            self.prev_press = None;
            self.seen_repeat = false;
            return Some(GestureAction::StopPushToTalk);
        }
        None
    }

    // --- Fallback path (Press events only; classify by inter-press timing) --

    fn on_press_fallback(&mut self, now: Instant) -> Option<GestureAction> {
        let gap = self.last_signal.map(|t| now.duration_since(t));
        self.last_signal = Some(now);
        self.down = true;

        // A fast burst means the key is physically held → push-to-talk.
        if gap.is_some_and(|g| g <= AUTOREPEAT_GAP) {
            self.double_candidate = None; // a burst is not a double-press
            if !self.ptt && !self.consumed {
                self.ptt = true;
                self.pending_tap = None;
                return Some(GestureAction::StartPushToTalk);
            }
            return None;
        }

        // Otherwise an isolated press: a first tap, a second tap, or the first
        // beat of a hold's auto-repeat (a following fast press will reveal which).
        if let Some(first) = self.pending_tap {
            if now.duration_since(first) <= DOUBLE_PRESS_WINDOW {
                self.pending_tap = None;
                self.double_candidate = Some(now);
                return None;
            }
        }
        self.pending_tap = Some(now);
        self.double_candidate = None;
        self.ptt = false;
        self.consumed = false;
        None
    }

    fn on_tick_fallback(&mut self, now: Instant) -> Option<GestureAction> {
        // Confirm a double-press once no auto-repeat burst has followed it.
        if let Some(t) = self.double_candidate {
            if now.duration_since(t) >= TAP_CONFIRM {
                self.double_candidate = None;
                self.pending_tap = None;
                self.consumed = true; // suppress push-to-talk if the 2nd tap is held
                return Some(GestureAction::ToggleLive);
            }
        }
        // Expire a lone first tap that never got a partner.
        if self
            .pending_tap
            .is_some_and(|t| now.duration_since(t) > DOUBLE_PRESS_WINDOW)
        {
            self.pending_tap = None;
        }
        // Infer release once presses stop arriving.
        if self
            .last_signal
            .is_some_and(|t| now.duration_since(t) >= REPEAT_TIMEOUT)
        {
            let was_ptt = self.ptt;
            self.down = false;
            self.ptt = false;
            self.consumed = false;
            return was_ptt.then_some(GestureAction::StopPushToTalk);
        }
        None
    }
}

#[cfg(test)]
mod gesture_tests {
    use super::*;

    fn binding() -> (KeyCode, KeyModifiers) {
        (KeyCode::F(5), KeyModifiers::NONE)
    }

    #[test]
    fn hold_starts_and_release_stops_push_to_talk() {
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        assert_eq!(g.on_key(KeyEventKind::Press, t0), None);
        assert_eq!(g.on_tick(t0 + Duration::from_millis(100)), None);
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(300)),
            Some(GestureAction::StartPushToTalk)
        );
        // Idempotent while held.
        assert_eq!(g.on_tick(t0 + Duration::from_millis(400)), None);
        assert_eq!(
            g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(500)),
            Some(GestureAction::StopPushToTalk)
        );
    }

    #[test]
    fn dropped_release_recovers_via_repeat_gap() {
        // Kitty mode, push-to-talk held. The terminal streams repeats, then the
        // key is released but its Release event is swallowed (macOS eating the
        // F5 key-up for system Dictation). The repeat gap must end the hold so
        // dictation can't get stuck recording forever.
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(300)),
            Some(GestureAction::StartPushToTalk)
        );
        // Auto-repeats arrive while the key is held.
        g.on_key(KeyEventKind::Repeat, t0 + Duration::from_millis(350));
        g.on_key(KeyEventKind::Repeat, t0 + Duration::from_millis(400));
        // No Release event ever comes. Before the timeout, nothing happens...
        assert_eq!(g.on_tick(t0 + Duration::from_millis(700)), None);
        // ...but once repeats have been silent past the timeout, recover.
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(900)),
            Some(GestureAction::StopPushToTalk)
        );
        // Idempotent: already stopped, no second stop.
        assert_eq!(g.on_tick(t0 + Duration::from_millis(1000)), None);
    }

    #[test]
    fn held_key_not_cut_off_before_first_repeat() {
        // The first auto-repeat can lag the press by the OS repeat delay; until a
        // repeat is actually seen, the safety net must not fire and end the hold.
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(300)),
            Some(GestureAction::StartPushToTalk)
        );
        // Well past REPEAT_TIMEOUT, but no repeat has landed yet → keep recording.
        assert_eq!(g.on_tick(t0 + Duration::from_millis(800)), None);
        // A real release still stops it normally.
        assert_eq!(
            g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(850)),
            Some(GestureAction::StopPushToTalk)
        );
    }

    #[test]
    fn dropped_release_double_press_toggles_live() {
        // Kitty mode in a terminal multiplexer (tmux/screen) that forwards Press
        // and Repeat but drops Release. The two quick taps of a double-press have
        // their key-ups swallowed, so `down` never clears. The second tap must
        // still be read as a fresh press and toggle live — otherwise it's
        // swallowed and the first tap is mistaken for a stuck push-to-talk (the
        // tmux "live won't start / won't stop / won't transcribe" bug).
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        // First tap — its Release never arrives, so the key looks held.
        assert_eq!(g.on_key(KeyEventKind::Press, t0), None);
        // Second tap soon after, still no Release nor Repeat seen for the first.
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(180)),
            Some(GestureAction::ToggleLive)
        );
    }

    #[test]
    fn press_during_active_hold_is_ignored() {
        // While a key is genuinely held (push-to-talk, auto-repeats streaming), a
        // stray Press must NOT be mistaken for a missed-release tap and toggle
        // live — only the repeat-gap safety net ends a real hold.
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(300)),
            Some(GestureAction::StartPushToTalk)
        );
        g.on_key(KeyEventKind::Repeat, t0 + Duration::from_millis(350));
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(360)),
            None
        );
    }

    #[test]
    fn quick_tap_does_not_start_push_to_talk() {
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        assert_eq!(
            g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(80)),
            None
        );
        assert_eq!(g.on_tick(t0 + Duration::from_millis(400)), None);
    }

    #[test]
    fn double_tap_toggles_live() {
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(60));
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(200)),
            Some(GestureAction::ToggleLive)
        );
        assert_eq!(
            g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(260)),
            None
        );
    }

    #[test]
    fn separated_taps_are_not_a_double_press() {
        let mut g = GestureState::new(binding(), true);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(60));
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(900)),
            None
        );
    }

    #[test]
    fn single_press_ends_live_session() {
        // Double-press starts live; once active, a single press ends it.
        let mut g = GestureState::new(binding(), true);
        g.set_live_active(true);
        let t0 = Instant::now();
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0),
            Some(GestureAction::ToggleLive)
        );
        // Held/auto-repeat of the same press must not re-toggle.
        assert_eq!(
            g.on_key(KeyEventKind::Repeat, t0 + Duration::from_millis(50)),
            None
        );
        assert_eq!(
            g.on_key(KeyEventKind::Release, t0 + Duration::from_millis(80)),
            None
        );
    }

    #[test]
    fn single_press_ends_live_session_in_fallback() {
        let mut g = GestureState::new(binding(), false);
        g.set_live_active(true);
        let t0 = Instant::now();
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0),
            Some(GestureAction::ToggleLive)
        );
        // Auto-repeat presses of the same hold don't re-toggle.
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(40)),
            None
        );
    }

    #[test]
    fn fallback_burst_starts_and_stops_push_to_talk() {
        let mut g = GestureState::new(binding(), false);
        let t0 = Instant::now();
        // First press, then (after the OS initial delay) an auto-repeat burst.
        assert_eq!(g.on_key(KeyEventKind::Press, t0), None);
        // The first repeat looks isolated...
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(400)),
            None
        );
        // ...a fast second repeat reveals the key is held → push-to-talk.
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(440)),
            Some(GestureAction::StartPushToTalk)
        );
        // Presses stop; the release timeout ends it.
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(440 + 500)),
            Some(GestureAction::StopPushToTalk)
        );
    }

    #[test]
    fn fallback_double_press_toggles_live() {
        let mut g = GestureState::new(binding(), false);
        let t0 = Instant::now();
        assert_eq!(g.on_key(KeyEventKind::Press, t0), None);
        // A second isolated tap soon after — a double-press candidate, not a burst.
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(200)),
            None
        );
        // No burst follows, so after the confirm window it toggles live.
        assert_eq!(
            g.on_tick(t0 + Duration::from_millis(200 + 180)),
            Some(GestureAction::ToggleLive)
        );
    }

    #[test]
    fn fallback_hold_burst_not_mistaken_for_double() {
        let mut g = GestureState::new(binding(), false);
        let t0 = Instant::now();
        g.on_key(KeyEventKind::Press, t0);
        // The first repeat looks isolated and sets a double-press candidate...
        g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(300));
        // ...but a fast repeat cancels it and starts push-to-talk instead.
        assert_eq!(
            g.on_key(KeyEventKind::Press, t0 + Duration::from_millis(340)),
            Some(GestureAction::StartPushToTalk)
        );
        // The confirm tick must NOT toggle live (the candidate was cancelled).
        assert_ne!(
            g.on_tick(t0 + Duration::from_millis(300 + 180)),
            Some(GestureAction::ToggleLive)
        );
    }

    #[test]
    fn fallback_single_press_times_out_as_a_tap() {
        let mut g = GestureState::new(binding(), false);
        let t0 = Instant::now();
        assert_eq!(g.on_key(KeyEventKind::Press, t0), None);
        assert_eq!(g.on_tick(t0 + Duration::from_millis(600)), None);
    }
}

/// End-to-end simulations of the key-event streams real terminal setups deliver
/// for the dictation key, run against the gesture recognizer exactly as the app
/// does: every key event plus a 25 ms tick cadence (denser than the app's 100 ms
/// poll, so no threshold is missed by quantization). Each test encodes one
/// terminal/multiplexer personality:
///
/// - **Native Kitty protocol** (Kitty, Ghostty, WezTerm, foot): Press + Repeat
///   while held + Release, capability query answers "yes".
/// - **Lying capability query** (some Ghostty setups): same events, but the
///   startup query said "no" — support is only proven mid-gesture.
/// - **Legacy native** (macOS Terminal.app, iTerm2 default): Press only; a held
///   key auto-repeats as more Presses. Query answers "no".
/// - **tmux/screen over a Kitty terminal**: query may answer "yes" while
///   Releases (and often Repeats) are not forwarded — held keys arrive as
///   legacy auto-repeat Presses.
/// - **macOS F5 interception**: the key-down reaches the app but macOS eats the
///   key-up for its own Dictation feature, so a Release never arrives.
#[cfg(test)]
mod terminal_scenario_tests {
    use super::*;

    const TICK_MS: u64 = 25;

    /// Drives a `GestureState` with a scripted event stream, ticking between
    /// events like the real event loop, and records every emitted action.
    struct Sim {
        g: GestureState,
        t0: Instant,
        clock_ms: u64,
        actions: Vec<(u64, GestureAction)>,
    }

    impl Sim {
        /// `release_seed` mirrors what `supports_keyboard_enhancement()` told
        /// the app at startup for this terminal.
        fn new(release_seed: bool) -> Self {
            Sim {
                g: GestureState::new((KeyCode::F(5), KeyModifiers::NONE), release_seed),
                t0: Instant::now(),
                clock_ms: 0,
                actions: Vec::new(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }

        /// Advance the clock to `ms`, running ticks on the way (like the app's
        /// poll loop does between key events).
        fn run_to(&mut self, ms: u64) {
            while self.clock_ms + TICK_MS <= ms {
                self.clock_ms += TICK_MS;
                let now = self.at(self.clock_ms);
                if let Some(a) = self.g.on_tick(now) {
                    self.actions.push((self.clock_ms, a));
                }
            }
        }

        fn key(&mut self, kind: KeyEventKind, ms: u64) {
            self.run_to(ms);
            self.clock_ms = ms;
            if let Some(a) = self.g.on_key(kind, self.at(ms)) {
                self.actions.push((ms, a));
            }
        }

        fn kinds(&self) -> Vec<GestureAction> {
            self.actions.iter().map(|(_, a)| *a).collect()
        }
    }

    use GestureAction::*;
    use KeyEventKind::*;

    // ---- native Kitty-protocol terminals (Ghostty, Kitty, WezTerm) ---------

    #[test]
    fn kitty_native_hold_with_repeats_is_one_ptt_session() {
        let mut s = Sim::new(true);
        s.key(Press, 0);
        // OS initial delay, then repeats stream while held.
        for ms in (500..1500).step_by(50) {
            s.key(Repeat, ms);
        }
        s.key(Release, 1500);
        s.run_to(2500);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
        // PTT started at the hold threshold, not at the first repeat.
        assert!(s.actions[0].0 <= 350, "start late: {:?}", s.actions);
        assert_eq!(s.actions[1].0, 1500, "stop must ride the real Release");
    }

    #[test]
    fn kitty_native_double_tap_toggles_live_then_single_tap_ends_it() {
        let mut s = Sim::new(true);
        s.key(Press, 0);
        s.key(Release, 60);
        s.key(Press, 250);
        assert_eq!(s.kinds(), vec![ToggleLive]);
        s.key(Release, 320);
        // Worker confirms live; a single tap later must end the session.
        s.g.set_live_active(true);
        s.key(Press, 2000);
        s.key(Release, 2070);
        s.run_to(3000);
        assert_eq!(s.kinds(), vec![ToggleLive, ToggleLive]);
    }

    // ---- Kitty terminal whose startup capability query wrongly said "no" ---

    #[test]
    fn lying_query_first_hold_still_starts_push_to_talk() {
        // Seeded into fallback mode, but the terminal really sends Repeats and
        // Releases. The FIRST gesture after launch is a hold — the first Repeat
        // must prove support, migrate the episode, and start PTT.
        let mut s = Sim::new(false);
        s.key(Press, 0);
        for ms in (350..900).step_by(50) {
            s.key(Repeat, ms);
        }
        s.key(Release, 900);
        s.run_to(1500);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
        assert_eq!(s.actions[1].0, 900);
    }

    #[test]
    fn lying_query_hold_survives_slow_initial_repeat_delay() {
        // macOS default "Delay Until Repeat" (~500ms) outlasts the fallback
        // path's REPEAT_TIMEOUT, so the press gets timed out in fallback before
        // the first Repeat proves Kitty support. The Repeat itself must restore
        // the down state (the key is evidently held) so the hold still works.
        let mut s = Sim::new(false);
        s.key(Press, 0);
        for ms in (600..1200).step_by(50) {
            s.key(Repeat, ms);
        }
        s.key(Release, 1200);
        s.run_to(1800);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
        assert_eq!(s.actions[1].0, 1200);
    }

    #[test]
    fn lying_query_first_double_tap_still_toggles_live() {
        // First gesture after launch is a double-tap. The Release of the first
        // tap proves support mid-gesture; the un-partnered fallback tap must
        // carry over as the double-press anchor.
        let mut s = Sim::new(false);
        s.key(Press, 0);
        s.key(Release, 60);
        s.key(Press, 250);
        assert_eq!(s.kinds(), vec![ToggleLive]);
    }

    #[test]
    fn lying_query_quick_tap_stays_inert() {
        let mut s = Sim::new(false);
        s.key(Press, 0);
        s.key(Release, 80);
        s.run_to(1500);
        assert_eq!(s.kinds(), vec![]);
    }

    // ---- legacy native terminals (macOS Terminal.app): Press only ----------

    #[test]
    fn legacy_terminal_hold_via_autorepeat_presses() {
        let mut s = Sim::new(false);
        s.key(Press, 0);
        for ms in (400..1200).step_by(50) {
            s.key(Press, ms); // OS auto-repeat delivered as plain Presses
        }
        s.run_to(2200);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
    }

    #[test]
    fn legacy_terminal_double_tap_toggles_live() {
        let mut s = Sim::new(false);
        s.key(Press, 0);
        s.key(Press, 220);
        s.run_to(500); // TAP_CONFIRM elapses with no burst
        assert_eq!(s.kinds(), vec![ToggleLive]);
    }

    // ---- tmux/screen: query says "yes" but events are legacy ---------------

    #[test]
    fn tmux_hold_slow_initial_delay_no_toggle_storm() {
        // Kitty mode believed active, but a held key arrives as auto-repeat
        // Presses (no Repeat/Release). Initial delay > HOLD_THRESHOLD: the tick
        // starts PTT first; the repeat presses must be read as repeats — not as
        // a stream of double-presses toggling live on and off.
        let mut s = Sim::new(true);
        s.key(Press, 0);
        for ms in (380..1400).step_by(50) {
            s.key(Press, ms);
        }
        s.run_to(2400);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
        // The stop comes from the repeat-gap net after presses cease.
        assert!(s.actions[1].0 >= 1350 && s.actions[1].0 <= 1900, "{:?}", s.actions);
    }

    #[test]
    fn tmux_hold_fast_initial_delay_no_toggle_storm() {
        // Initial delay shorter than AUTOREPEAT_GAP: the burst itself reveals
        // the hold before the tick threshold.
        let mut s = Sim::new(true);
        s.key(Press, 0);
        for ms in (80..900).step_by(80) {
            s.key(Press, ms);
        }
        s.run_to(1900);
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
    }

    #[test]
    fn tmux_double_tap_toggles_live_despite_dropped_releases() {
        let mut s = Sim::new(true);
        s.key(Press, 0);
        s.key(Press, 200);
        assert_eq!(s.kinds(), vec![ToggleLive]);
        // And once live is confirmed, a single press still ends the session.
        s.g.set_live_active(true);
        s.key(Press, 2000);
        s.run_to(3000);
        assert_eq!(s.kinds(), vec![ToggleLive, ToggleLive]);
    }

    // ---- macOS eating the F5 key-up (system Dictation) ---------------------

    #[test]
    fn eaten_keyup_tap_cannot_stay_stuck_recording() {
        // A quick tap whose Release is swallowed before any repeat: the hold
        // threshold misreads it as PTT (nothing distinguishes it from a real
        // hold), but the NEXT press must end the phantom instead of being
        // ignored — previously this recorded forever.
        let mut s = Sim::new(true);
        s.key(Press, 0);
        s.run_to(1200); // phantom PTT starts at the hold threshold
        assert_eq!(s.kinds(), vec![StartPushToTalk]);
        s.key(Press, 1500); // user taps again to unstick it
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
        // ...and a quick second tap after the recovery reads as a double-press.
        s.key(Press, 1750);
        assert_eq!(
            s.kinds(),
            vec![StartPushToTalk, StopPushToTalk, ToggleLive]
        );
    }

    #[test]
    fn eaten_keyup_real_hold_still_ends_via_repeat_gap() {
        // A genuine hold with repeats whose final Release is eaten: the
        // existing repeat-gap net must still end it (regression guard).
        let mut s = Sim::new(true);
        s.key(Press, 0);
        for ms in (500..1000).step_by(50) {
            s.key(Repeat, ms);
        }
        s.run_to(2000); // no Release ever arrives
        assert_eq!(s.kinds(), vec![StartPushToTalk, StopPushToTalk]);
    }
}

#[cfg(test)]
mod dictation_key_tests {
    use super::*;
    use crate::storage::Store;

    fn app_with_dictation_key(key: &str) -> App {
        let dir = crate::testutil::TempDir::new("ant-dk");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let cfg = Config {
            dictation_key: key.to_string(),
            ..Config::default()
        };
        let mut app = App::new(cfg, store);
        app.test_temp_guard = Some(dir);
        app
    }

    /// The gesture recognizer must bind whatever `dictation_key` the config sets —
    /// this is the end-to-end proof that the config value (not a hard-coded
    /// default) drives the binding.
    #[test]
    fn app_binds_the_configured_dictation_key() {
        let app = app_with_dictation_key("ctrl+g");
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert!(app.gesture.matches(&ctrl('g')));
        assert!(!app.gesture.matches(&ctrl('d')));

        let app = app_with_dictation_key("F5");
        assert!(app
            .gesture
            .matches(&KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE)));
        assert!(!app
            .gesture
            .matches(&KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)));
    }

    /// A Repeat or Release of ANY key (here an ordinary letter) proves the
    /// Kitty protocol and upgrades the recognizer out of fallback mode.
    #[test]
    fn any_repeat_or_release_upgrades_release_support() {
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let mut app = app_with_dictation_key("F5");
            app.set_release_supported(false);
            assert!(!app.gesture.release_supported);
            let mut ev = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
            ev.kind = kind;
            app.on_key_event(ev);
            assert!(
                app.gesture.release_supported,
                "{kind:?} must prove Kitty support"
            );
        }
    }

    /// The dictation key only drives the gesture recognizer in the editor with
    /// no modal open — on the list screen it must leave the gesture untouched.
    #[test]
    fn dictation_key_is_scoped_to_the_editor() {
        let mut app = app_with_dictation_key("F5");
        let f5 = KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE);
        app.on_key_event(f5); // list screen
        assert!(!app.gesture.down, "gesture engaged outside the editor");

        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(matches!(app.screen, Screen::Editor));
        app.on_key_event(f5); // editor: a single Press arms the gesture
        assert!(app.gesture.down, "gesture must engage in the editor");
    }

    /// Ctrl+C/Ctrl+Q normally quit outright, but a user who has rebound
    /// dictation onto that same combo must keep it — the quit intercept has to
    /// step aside rather than swallow their custom binding.
    #[test]
    fn quit_combo_is_not_stolen_when_rebound_to_dictation() {
        let mut app = app_with_dictation_key("ctrl+c");
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)); // -> editor
        assert!(matches!(app.screen, Screen::Editor));

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.on_key_event(ctrl_c);
        assert!(
            app.gesture.down,
            "the rebound combo must still drive dictation"
        );
        assert!(!app.should_quit, "a rebound combo must not also quit");
    }
}

#[cfg(test)]
mod refine_save_tests {
    use super::*;
    use crate::storage::Store;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    /// Regression: an empty `model` in config.toml (seen in the wild after a
    /// hand-edited config moved the model name into `api_key`) must fail fast
    /// with guidance — not send a request that hangs until the timeout.
    #[test]
    fn refine_with_empty_model_fails_fast_with_guidance() {
        let dir = crate::testutil::TempDir::new("ant-empty-model");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let cfg = Config {
            model: String::new(),
            auto_start_server: false,
            ..Config::default()
        };
        let mut app = App::new(cfg, store);
        app.test_temp_guard = Some(dir);
        app.new_note();
        app.textarea.insert_str("raw note text");

        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(
            !app.is_refining(),
            "no refine request may be spawned without a model"
        );
        match &app.modal {
            Modal::SetupNeeded(msg) => {
                assert!(
                    msg.contains("model"),
                    "guidance must name the `model` key, got: {msg}"
                );
            }
            _ => panic!("expected SetupNeeded guidance modal"),
        }
    }

    #[test]
    fn failed_save_after_refine_keeps_buffer_dirty() {
        let dir = crate::testutil::TempDir::new("ant-refine-save");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);
        app.new_note();
        app.textarea.insert_str("hello");

        // Make the notes directory unwritable so the post-refine save fails.
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(&dir, perms).unwrap();

        let (tx, rx) = mpsc::channel();
        tx.send(RefineMsg::Done("refined text".to_string())).unwrap();
        app.refine_rx = Some(rx);
        app.poll_refine();

        assert!(
            app.dirty,
            "buffer must stay dirty when the post-refine save fails, so autosave retries"
        );
        assert!(matches!(app.refine_status, RefineStatus::Error));

        // Restore write permission (also needed so the temp dir can be cleaned up)
        // and confirm a later successful save clears dirty as normal.
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&dir, perms).unwrap();
        app.test_temp_guard = Some(dir);
        app.autosave();
        assert!(!app.dirty, "a subsequent successful save must clear dirty");
    }

    #[test]
    fn skipped_setup_shows_install_guidance_instead_of_a_raw_server_error() {
        let dir = crate::testutil::TempDir::new("ant-setup-needed");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);
        app.test_temp_guard = Some(dir);

        // Simulate a launch failure recorded at startup (setup skipped, MLX not
        // installed), then a refine attempt via Ctrl+R.
        app.server_start_error = Some("the MLX AI server exited immediately".into());
        app.new_note();
        app.textarea.insert_str("some raw note text");
        app.start_refine();

        match &app.modal {
            Modal::SetupNeeded(msg) => {
                assert!(msg.contains("pip install mlx-lm"), "should tell the MLX user how to install: {msg}");
                assert!(msg.contains("memo --setup"), "should reference the correct setup command: {msg}");
                assert!(
                    msg.contains("the MLX AI server exited immediately"),
                    "must surface the actual server error, not hide it behind generic guidance: {msg}"
                );
            }
            _ => panic!("expected a SetupNeeded modal after a refine with an unstarted server"),
        }
        // A guidance modal must not report the refine as failed/completed.
        assert!(matches!(app.refine_status, RefineStatus::Idle));
    }

    #[test]
    fn setup_needed_message_is_provider_specific() {
        let dir = crate::testutil::TempDir::new("ant-setup-msg");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut cfg = Config::default();
        cfg.provider = Provider::Ollama;
        cfg.model = "qwen2.5:0.5b".into();
        let mut app = App::new(cfg, store);
        app.test_temp_guard = Some(dir);
        let msg = app.setup_needed_message();
        assert!(msg.contains("ollama pull qwen2.5:0.5b"), "Ollama guidance must name the pull command: {msg}");
        assert!(!msg.contains("pip install"), "Ollama guidance must not mention MLX: {msg}");
    }

    #[test]
    fn delete_selected_surfaces_fs_errors_instead_of_reporting_success() {
        let dir = crate::testutil::TempDir::new("ant-delete");
        let store = Store::new(dir.to_path_buf()).unwrap();
        let mut app = App::new(Config::default(), store);

        app.new_note();
        app.textarea.insert_str("hello");
        app.dirty = true;
        app.leave_editor();
        assert_eq!(app.notes.len(), 1);

        // Removing a file requires write permission on its directory.
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(&dir, perms).unwrap();

        app.selected = 0;
        app.delete_selected();

        // Restore write permission before asserting, so a failure doesn't leak
        // an unremovable temp directory.
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&dir, perms).unwrap();
        app.test_temp_guard = Some(dir);

        assert!(
            matches!(app.modal, Modal::Error(_)),
            "a failed delete must surface an error, not report success"
        );
        assert_eq!(
            app.notes.len(),
            1,
            "the note must still be listed since the delete failed"
        );
    }
}

#[cfg(test)]
mod level_tests {
    use super::*;

    #[test]
    fn normalize_level_maps_rms_into_unit_range() {
        assert_eq!(normalize_level(0.0), 0.0);
        // Saturates at full scale and never exceeds 1 for louder-than-full input.
        assert_eq!(normalize_level(LEVEL_FULL_SCALE), 1.0);
        assert_eq!(normalize_level(LEVEL_FULL_SCALE * 4.0), 1.0);
        // The sqrt curve lifts quiet speech to a visible share of the travel.
        let quiet = normalize_level(LEVEL_FULL_SCALE * 0.25);
        assert!((quiet - 0.5).abs() < 1e-6);
    }
}
