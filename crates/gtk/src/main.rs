//! Hardware Tool: the GTK 4 and libadwaita front end for hwtool.
//!
//! The app never runs as root and has no logic of its own. It reads state
//! with `hwtool --json ...`, shows the plan of `hwtool ... --dry-run` in a
//! confirmation dialog, and runs the change with
//! `pkexec /usr/bin/hwtool ... --yes --expect-plan <fingerprint>` (polkit
//! action io.github.roxora_os.hwtool.run), so what runs as root is the plan
//! the user confirmed. While a change runs a dialog lists the plan's steps
//! with their state, a progress bar and hwtool's output, read from
//! `--progress-json`; the pages are insensitive, a banner says so, and the
//! window cannot be closed.
//!
//! Uses libadwaita 1.5 (Ubuntu 24.04), laid out like GNOME Settings: an
//! AdwNavigationSplitView with the pages in a sidebar, collapsed to one
//! pane below 550sp; AdwToolbarView, AdwBanner, AdwToastOverlay,
//! AdwPreferencesPage, AdwSwitchRow, AdwComboRow, AdwSpinRow, AdwEntryRow,
//! AdwStatusPage and AdwAlertDialog.
//!
//! Environment: HWTOOL_GTK_PAGE (board, overlays, interfaces, kernel, boot,
//! cpu, memory, devices or npu; "boot" is the Boot page: boot options,
//! devices, bootloader version and boot order, migration),
//! HWTOOL_GTK_SIZE (WIDTHxHEIGHT), HWTOOL_GTK_DARK=1, HWTOOL_GTK_EXIT_AFTER_MS
//! and HWTOOL_GTK_SCREENSHOT (save the window as PNG to that path, then
//! quit). Built with the `test-hooks` feature only, for CI: HWTOOL_CLI,
//! HWTOOL_ROOT (passed as --root), HWTOOL_GTK_NO_PKEXEC=1,
//! HWTOOL_GTK_DEMO_BUSY=1, HWTOOL_GTK_DEMO_CONFIRM=1 (open the
//! confirmation of a bootloader write) and HWTOOL_GTK_DEMO_APPLY (`real`
//! enables the overlay sample-display without asking; `running` and
//! `failed` show a recorded kernel switch). Release packages are built
//! without it, so the app always runs /usr/bin/hwtool through pkexec.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::Value;

#[macro_use]
mod i18n;
mod progress;

use progress::{Model, Outcome, StepState};

const APP_ID: &str = "io.github.roxora_os.HwTool";

const CSS: &str = "
.tag {
  padding: 2px 8px;
  border-radius: 999px;
  background-color: alpha(@accent_bg_color, 0.15);
  color: @accent_color;
  font-size: smaller;
  font-weight: bold;
}
.tag.warning {
  background-color: alpha(@warning_bg_color, 0.2);
  color: @warning_color;
}
.tag.success {
  background-color: alpha(@success_bg_color, 0.2);
  color: @success_color;
}
.plan {
  font-family: monospace;
  font-size: smaller;
}
";

/// Sidebar pages: name, icon.
const PAGES: &[(&str, &str)] = &[
    ("board", "computer-symbolic"),
    ("overlays", "view-list-symbolic"),
    ("interfaces", "input-dialpad-symbolic"),
    ("kernel", "emblem-system-symbolic"),
    ("boot", "drive-harddisk-symbolic"),
    ("cpu", "power-profile-performance-symbolic"),
    ("memory", "media-flash-symbolic"),
    ("devices", "preferences-other-symbolic"),
    ("npu", "applications-science-symbolic"),
];

/// The title of a sidebar page.
fn page_title(name: &str) -> String {
    match name {
        "board" => tr!("Board"),
        "overlays" => tr!("Overlays"),
        "interfaces" => tr!("Pin Header"),
        "kernel" => tr!("Kernel"),
        "boot" => tr!("Boot"),
        "cpu" => tr!("CPU"),
        "memory" => tr!("Memory"),
        "devices" => tr!("Devices"),
        "npu" => tr!("NPU"),
        other => other.to_string(),
    }
}

struct Ctx {
    window: adw::ApplicationWindow,
    stack: adw::ViewStack,
    banner: adw::Banner,
    toasts: adw::ToastOverlay,
    busy: Cell<bool>,
    cli: String,
    root: Option<String>,
    pkexec: bool,
    pages: RefCell<Vec<(String, adw::Bin)>>,
}

type Shared = Rc<Ctx>;

/// One hwtool command: its words, then names passed after `--`.
#[derive(Clone)]
struct Cmd {
    args: Vec<String>,
    names: Vec<String>,
}

impl Cmd {
    fn new(args: &[&str]) -> Self {
        Cmd {
            args: args.iter().map(|s| s.to_string()).collect(),
            names: Vec::new(),
        }
    }

    /// The command with `flags` before the names, which follow `--` so a
    /// name can never be read as an option.
    fn argv(&self, flags: &[String]) -> Vec<String> {
        let mut v = self.args.clone();
        v.extend(flags.iter().cloned());
        if !self.names.is_empty() {
            v.push("--".into());
            v.extend(self.names.iter().cloned());
        }
        v
    }
}

fn euid_is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|e| e == "0"))
        })
        .unwrap_or(false)
}

#[cfg(feature = "test-hooks")]
fn hooks() -> (String, Option<String>, bool) {
    (
        std::env::var("HWTOOL_CLI").unwrap_or_else(|_| "/usr/bin/hwtool".into()),
        std::env::var("HWTOOL_ROOT").ok().filter(|s| !s.is_empty()),
        std::env::var("HWTOOL_GTK_NO_PKEXEC").as_deref() != Ok("1"),
    )
}

#[cfg(not(feature = "test-hooks"))]
fn hooks() -> (String, Option<String>, bool) {
    ("/usr/bin/hwtool".into(), None, true)
}

fn errln(msg: &str) {
    let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("{msg}\n").as_bytes());
}

fn main() -> glib::ExitCode {
    i18n::init();
    if euid_is_root() {
        errln(&format!(
            "hwtool-gtk: {}",
            tr!("do not run this app as root; it asks for the administrator password when it changes something")
        ));
        return glib::ExitCode::FAILURE;
    }
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(d) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &d,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        match std::env::var("HWTOOL_GTK_DARK").as_deref() {
            Ok("1") => adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark),
            Ok("0") => adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceLight),
            _ => {}
        }
    });
    app.connect_activate(build_ui);
    app.run_with_args::<&str>(&[])
}

fn build_ui(app: &adw::Application) {
    let (w, h) = std::env::var("HWTOOL_GTK_SIZE")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((900, 700));
    let stack = adw::ViewStack::new();
    gtk::Window::set_default_icon_name(APP_ID);
    let menu = gio::Menu::new();
    menu.append(Some(&tr!("About Hardware Tool")), Some("app.about"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text(tr!("Main Menu"))
        .primary(true)
        .build();
    // GNOME Settings layout: pages in a sidebar, the page beside it; below
    // 550sp the sidebar and the page are shown one at a time.
    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.set_title_widget(Some(&adw::WindowTitle::new(&tr!("Hardware Tool"), "")));
    sidebar_header.pack_end(&menu_button);
    let list = gtk::ListBox::new();
    list.add_css_class("navigation-sidebar");
    let sidebar_view = adw::ToolbarView::new();
    sidebar_view.add_top_bar(&sidebar_header);
    sidebar_view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build(),
    ));
    let sidebar = adw::NavigationPage::builder()
        .title(tr!("Hardware Tool"))
        .tag("sidebar")
        .child(&sidebar_view)
        .build();

    let banner = adw::Banner::new(&tr!(
        "A change is running. Do not switch the board off and do not close this window."
    ));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.add_top_bar(&banner);
    view.set_content(Some(&toasts));
    let content = adw::NavigationPage::builder()
        .title(page_title("board"))
        .tag("content")
        .child(&view)
        .build();
    let split = adw::NavigationSplitView::builder()
        .sidebar(&sidebar)
        .content(&content)
        .min_sidebar_width(200.0)
        .max_sidebar_width(260.0)
        .build();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .icon_name(APP_ID)
        .title(tr!("Hardware Tool"))
        .default_width(w)
        .default_height(h)
        .width_request(360)
        .height_request(294)
        .content(&split)
        .build();
    let narrow = adw::Breakpoint::new(
        adw::BreakpointCondition::parse("max-width: 550sp").expect("valid breakpoint"),
    );
    narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(narrow);

    let about = gio::SimpleAction::new("about", None);
    let win_about = window.clone();
    about.connect_activate(move |_, _| {
        adw::AboutDialog::builder()
            .application_name(tr!("Hardware Tool"))
            .application_icon(APP_ID)
            .developer_name(tr!("Roxora Project"))
            .developers(["Ga Hing Woo https://github.com/gahingwoo"])
            // The app icon, from roxora-os/design icons/hwtool.
            .artists([
                "DavidQyn https://github.com/DavidQyn",
                "Ga Hing Woo https://github.com/gahingwoo",
            ])
            // GNOME's convention: the translators of this language.
            .translator_credits(tr!("translator-credits"))
            .version(env!("CARGO_PKG_VERSION"))
            .website("https://github.com/roxora-os/hwtool")
            .issue_url("https://github.com/roxora-os/hwtool/issues")
            .license_type(gtk::License::Gpl20Only)
            .build()
            .present(Some(&win_about));
    });
    app.add_action(&about);
    let (cli, root, pkexec) = hooks();
    let ctx: Shared = Rc::new(Ctx {
        window: window.clone(),
        stack: stack.clone(),
        banner,
        toasts,
        busy: Cell::new(false),
        cli,
        root,
        pkexec,
        pages: RefCell::new(Vec::new()),
    });
    for (name, icon_name) in PAGES {
        let title = page_title(name);
        let holder = adw::Bin::new();
        stack.add_titled(&holder, Some(name), &title);
        ctx.pages.borrow_mut().push((name.to_string(), holder));
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        b.append(&icon(icon_name));
        b.append(
            &gtk::Label::builder()
                .label(title.as_str())
                .xalign(0.0)
                .build(),
        );
        let r = gtk::ListBoxRow::builder().child(&b).build();
        r.set_widget_name(name);
        list.append(&r);
    }
    let (stack2, content2, split2) = (stack.clone(), content.clone(), split.clone());
    list.connect_row_activated(move |_, r| {
        let name = r.widget_name();
        stack2.set_visible_child_name(&name);
        if PAGES.iter().any(|(n, _)| *n == name.as_str()) {
            content2.set_title(&page_title(&name));
        }
        split2.set_show_content(true);
    });
    let select = {
        let list = list.clone();
        move |name: &str| {
            let mut i = 0;
            while let Some(r) = list.row_at_index(i) {
                if r.widget_name() == name {
                    list.select_row(Some(&r));
                    r.emit_activate();
                    return;
                }
                i += 1;
            }
        }
    };
    select("board");
    split.set_show_content(false);

    // While a change runs the window stays open: closing it would leave the
    // change without anyone to show its result to.
    let ctx_close = ctx.clone();
    window.connect_close_request(move |_| {
        if ctx_close.busy.get() {
            alert(
                &ctx_close,
                &tr!("A Change Is Running"),
                &tr!("Wait until it has finished. Closing the window would not stop it, and you would not see whether it worked."),
            );
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });

    refresh(&ctx);
    if let Ok(p) = std::env::var("HWTOOL_GTK_PAGE") {
        select(&p);
    }
    window.present();
    #[cfg(feature = "test-hooks")]
    {
        if std::env::var("HWTOOL_GTK_DEMO_BUSY").as_deref() == Ok("1") {
            set_busy(&ctx, true);
        }
        if std::env::var("HWTOOL_GTK_DEMO_CONFIRM").as_deref() == Ok("1") {
            let c = Cmd::new(&["boot", "write-bootloader", "--target", "spi"]);
            propose(&ctx, &tr!("Write the Bootloader?"), vec![c], true);
        }
        match std::env::var("HWTOOL_GTK_DEMO_APPLY").as_deref() {
            Ok("real") => {
                let mut c = Cmd::new(&["overlays", "enable"]);
                c.names = vec!["sample-display".to_string()];
                match dry_run(&ctx, &[c]) {
                    Ok(p) => execute(&ctx, p.commands),
                    Err(e) => alert(&ctx, &tr!("Not Possible"), &strip_prefix(&e)),
                }
            }
            Ok("running") => demo_apply(&ctx, false),
            Ok("failed") => demo_apply(&ctx, true),
            _ => {}
        }
    }
    if let Ok(path) = std::env::var("HWTOOL_GTK_SCREENSHOT") {
        let app = app.clone();
        let win = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(2000), move || {
            if let Err(e) = screenshot(&win, &path) {
                errln(&format!("hwtool-gtk: screenshot failed: {e}"));
            }
            app.quit();
        });
    }
    if let Some(ms) = std::env::var("HWTOOL_GTK_EXIT_AFTER_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        let app = app.clone();
        glib::timeout_add_local_once(Duration::from_millis(ms), move || app.quit());
    }
}

/// Render the whole window (header bar, page and any open dialog) to PNG.
fn screenshot(window: &adw::ApplicationWindow, path: &str) -> Result<(), String> {
    let paintable = gtk::WidgetPaintable::new(Some(window));
    let image = paintable.current_image();
    let (w, h) = (window.width(), window.height());
    let snap = gtk::Snapshot::new();
    image.snapshot(&snap, f64::from(w), f64::from(h));
    let node = snap.to_node().ok_or("the window drew nothing")?;
    let renderer = window.renderer().ok_or("the window has no renderer")?;
    let texture = renderer.render_texture(&node, None);
    texture.save_to_png(path).map_err(|e| e.to_string())
}

// ---- talking to hwtool ----------------------------------------------------

fn base_args(ctx: &Ctx) -> Vec<String> {
    let mut v = vec![ctx.cli.clone()];
    if let Some(r) = &ctx.root {
        v.push("--root".into());
        v.push(r.clone());
    }
    v
}

/// Run hwtool as the current user and return stdout, or the error output.
fn run_cli(ctx: &Ctx, args: &[String]) -> Result<String, String> {
    let argv = [base_args(ctx), args.to_vec()].concat();
    match Command::new(&argv[0]).args(&argv[1..]).output() {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(tr!(
            "cannot run {program}: {error}",
            program = ctx.cli,
            error = e
        )),
    }
}

fn json(ctx: &Ctx, args: &[&str]) -> Result<Value, String> {
    let mut a = vec!["--json".to_string()];
    a.extend(args.iter().map(|s| s.to_string()));
    let out = run_cli(ctx, &a)?;
    serde_json::from_str(&out).map_err(|e| tr!("unexpected output from hwtool: {error}", error = e))
}

fn strip_prefix(e: &str) -> String {
    e.strip_prefix("hwtool: ").unwrap_or(e).to_string()
}

/// A command whose plan was shown: the plan's fingerprint and its steps.
#[derive(Clone)]
struct Confirmed {
    cmd: Cmd,
    fingerprint: String,
    steps: Vec<String>,
}

struct Proposal {
    /// The plans as text, for the confirmation.
    text: String,
    commands: Vec<Confirmed>,
}

/// Ask hwtool, as the user, what `commands` would do.
fn dry_run(ctx: &Ctx, commands: &[Cmd]) -> Result<Proposal, String> {
    let mut text = String::new();
    let mut confirmed = Vec::new();
    for c in commands {
        let mut a = vec!["--json".to_string()];
        a.extend(c.argv(&["--dry-run".to_string()]));
        let v = run_cli(ctx, &a)
            .and_then(|o| serde_json::from_str::<Value>(&o).map_err(|e| e.to_string()))?;
        text.push_str(v["text"].as_str().unwrap_or(""));
        text.push('\n');
        let steps = v["plan"]["steps"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| s["description"].as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default();
        confirmed.push(Confirmed {
            cmd: c.clone(),
            fingerprint: v["fingerprint"].as_str().unwrap_or("").to_string(),
            steps,
        });
    }
    Ok(Proposal {
        text,
        commands: confirmed,
    })
}

/// Show what `commands` would do, and run them after the user agrees.
fn propose(ctx: &Shared, heading: &str, commands: Vec<Cmd>, destructive: bool) {
    propose_or(ctx, heading, commands, destructive, || {});
}

/// [`propose`], calling `cancelled` when nothing runs (a switch or a choice
/// that started it goes back).
fn propose_or(
    ctx: &Shared,
    heading: &str,
    commands: Vec<Cmd>,
    destructive: bool,
    cancelled: impl Fn() + 'static,
) {
    if ctx.busy.get() {
        alert(
            ctx,
            &tr!("A Change Is Running"),
            &tr!("Wait until it has finished."),
        );
        cancelled();
        return;
    }
    let proposal = match dry_run(ctx, &commands) {
        Ok(p) => p,
        Err(e) => {
            alert(ctx, &tr!("Not Possible"), &strip_prefix(&e));
            cancelled();
            return;
        }
    };
    let (text, confirmed) = (proposal.text, proposal.commands);
    let dialog = adw::AlertDialog::new(
        Some(heading),
        Some(
            tr!("hwtool will do exactly this, as administrator. Read it before you go on.")
                .as_str(),
        ),
    );
    dialog.set_extra_child(Some(&plan_view(text.trim_end())));
    dialog.add_response("cancel", &tr!("Cancel"));
    dialog.add_response(
        "apply",
        &if destructive {
            tr!("Go Ahead")
        } else {
            tr!("Apply")
        },
    );
    dialog.set_response_appearance(
        "apply",
        if destructive {
            adw::ResponseAppearance::Destructive
        } else {
            adw::ResponseAppearance::Suggested
        },
    );
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let ctx2 = ctx.clone();
    dialog.connect_response(None, move |_, r| {
        if r == "apply" {
            execute(&ctx2, confirmed.clone());
        } else {
            cancelled();
        }
    });
    dialog.present(Some(&ctx.window));
}

fn plan_view(text: &str) -> gtk::ScrolledWindow {
    let view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    view.add_css_class("plan");
    view.buffer().set_text(text);
    let sw = gtk::ScrolledWindow::builder()
        .child(&view)
        .min_content_height(260)
        .max_content_height(420)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    sw.add_css_class("card");
    sw
}

fn set_busy(ctx: &Ctx, busy: bool) {
    ctx.busy.set(busy);
    ctx.stack.set_sensitive(!busy);
    ctx.banner.set_revealed(busy);
}

/// What the thread that runs hwtool tells the window.
enum Msg {
    /// Command number `0` starts.
    Begin(usize),
    /// A line of its standard output: a progress event.
    Out(String),
    /// A line of its standard error.
    Err(String),
    /// It ended with this exit status; the flag says it was the last one.
    Exit(Option<i32>, bool),
    /// It could not be started.
    NoStart(String),
}

/// Call `f` with each line `r` gives, as it arrives.
fn each_line(r: impl Read, mut f: impl FnMut(String)) {
    let mut r = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                f(line.trim_end_matches(['\n', '\r']).to_string());
            }
        }
    }
}

/// Run the commands one after the other, stopping at the first that fails,
/// and send what they print. Runs in a thread of its own.
fn run_commands(commands: Vec<Vec<String>>, tx: mpsc::Sender<Msg>) {
    let count = commands.len();
    for (i, argv) in commands.into_iter().enumerate() {
        let _ = tx.send(Msg::Begin(i));
        let child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(Msg::NoStart(tr!(
                    "cannot start {program}: {error}",
                    program = argv[0],
                    error = e
                )));
                return;
            }
        };
        let errors = child.stderr.take().map(|e| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                each_line(e, |l| {
                    let _ = tx.send(Msg::Err(l));
                });
            })
        });
        if let Some(out) = child.stdout.take() {
            each_line(out, |l| {
                let _ = tx.send(Msg::Out(l));
            });
        }
        if let Some(h) = errors {
            let _ = h.join();
        }
        let code = child.wait().ok().and_then(|s| s.code());
        let _ = tx.send(Msg::Exit(code, i + 1 == count));
        if code != Some(0) {
            return;
        }
    }
}

/// Run the confirmed commands as administrator and show how they go.
fn execute(ctx: &Shared, commands: Vec<Confirmed>) {
    let mut argvs = Vec::new();
    for c in &commands {
        let mut argv: Vec<String> = Vec::new();
        if ctx.pkexec {
            argv.push("pkexec".into());
        }
        argv.extend(base_args(ctx));
        argv.extend(c.cmd.argv(&[
            "--yes".to_string(),
            "--progress-json".to_string(),
            "--expect-plan".to_string(),
            c.fingerprint.clone(),
        ]));
        argvs.push(argv);
    }
    let plans: Vec<Vec<String>> = commands.into_iter().map(|c| c.steps).collect();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run_commands(argvs, tx));
    follow(ctx, Model::new(&plans), rx);
}

/// Show the change in a dialog and keep it up to date from `rx` until the
/// change has ended. The window stays responsive: hwtool runs in another
/// thread, and this only looks at what has arrived, a few times a second.
fn follow(ctx: &Shared, mut model: Model, rx: mpsc::Receiver<Msg>) {
    set_busy(ctx, true);
    let view = ApplyView::new(&model);
    view.dialog.present(Some(&ctx.window));
    let ctx = ctx.clone();
    glib::timeout_add_local(Duration::from_millis(80), move || {
        loop {
            match rx.try_recv() {
                Ok(Msg::Begin(i)) => model.begin(i),
                Ok(Msg::Out(l)) => model.line(&l),
                Ok(Msg::Err(l)) => model.error_line(&l),
                Ok(Msg::Exit(code, last)) => model.exit(code, last),
                Ok(Msg::NoStart(e)) => model.spawn_failed(&e),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !model.finished() {
                        model.lost();
                    }
                    break;
                }
            }
        }
        view.show(&model);
        if model.finished() {
            set_busy(&ctx, false);
            refresh(&ctx);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// A recorded kernel switch, for screenshots: in the middle of installing
/// the packages, or failed there and cleaned up.
#[cfg(feature = "test-hooks")]
fn demo_apply(ctx: &Shared, failed: bool) {
    // hwtool's own messages, in the language hwtool would print them.
    let hw = |msgid: &str, args: &[(&str, &dyn std::fmt::Display)]| {
        i18n::fill(&i18n::cli_gettext(msgid), args)
    };
    let save = "Save {name} {version} for 'hwtool kernel revert'";
    let version = "26.11.0-trunk";
    let env = "/boot/armbianEnv.txt";
    let steps = [
        hw("Refresh the package lists", &[]),
        hw(
            save,
            &[
                ("name", &"linux-image-edge-rockchip64"),
                ("version", &version),
            ],
        ),
        hw(
            save,
            &[
                ("name", &"linux-dtb-edge-rockchip64"),
                ("version", &version),
            ],
        ),
        hw("Back up {path}", &[("path", &env)]),
        hw(
            "Install the {target} kernel, device tree and U-Boot packages",
            &[("target", &"vendor")],
        ),
        hw(
            "Check that the new kernel and its device tree are in place",
            &[],
        ),
        hw("Write the new {path}", &[("path", &env)]),
        hw("Remove the old kernel and device tree packages", &[]),
        hw("Show where /boot points now", &[]),
    ];
    let of = steps.len();
    let (tx, rx) = mpsc::channel();
    let send = |v: Value| {
        let _ = tx.send(Msg::Out(v.to_string()));
    };
    let _ = tx.send(Msg::Begin(0));
    send(serde_json::json!({
        "event": "plan",
        "title": hw(
            "Switch {board} from kernel branch {from} to {target}",
            &[("board", &"radxa-rock-4d"), ("from", &"edge"), ("target", &"vendor")],
        ),
        "steps": steps, "reboot": true,
    }));
    let log = "/var/log/hwtool/20261115T093012Z.log";
    send(serde_json::json!({"event": "log", "line": hw("Log: {log}", &[("log", &log)])}));
    for (i, title) in steps.iter().enumerate().take(5) {
        let step = |state: &str| {
            serde_json::json!({
                "event": "step", "step": i + 1, "of": of, "title": title, "state": state,
            })
        };
        send(step("running"));
        send(serde_json::json!({
            "event": "log", "line": format!("[{}/{of}] {title}", i + 1),
        }));
        if i < 4 {
            send(step("done"));
        }
    }
    for line in [
        "Reading package lists...",
        "Building dependency tree...",
        "The following NEW packages will be installed:",
        "  linux-dtb-vendor-rk35xx linux-image-vendor-rk35xx linux-u-boot-radxa-rock-4d-vendor",
        "Unpacking linux-image-vendor-rk35xx (26.5.2) ...",
    ] {
        send(serde_json::json!({"event": "log", "line": line}));
    }
    send(serde_json::json!({
        "event": "progress", "step": 5, "percent": 62.0,
        "detail": "Unpacking linux-image-vendor-rk35xx (arm64)",
    }));
    if failed {
        let why = hw(
            "{command} exited with {status}",
            &[
                (
                    "command",
                    &"apt-get install -y linux-image-vendor-rk35xx linux-dtb-vendor-rk35xx \
                      linux-u-boot-radxa-rock-4d-vendor",
                ),
                ("status", &"exit status: 100"),
            ],
        );
        send(serde_json::json!({
            "event": "log",
            "line": "dpkg: error processing package linux-dtb-vendor-rk35xx (--configure):",
        }));
        send(serde_json::json!({
            "event": "step", "step": 5, "of": of, "title": steps[4], "state": "failed",
            "error": why,
        }));
        for title in [
            hw("Put back {path} from this run's backup", &[("path", &env)]),
            hw(
                "Reinstall the old packages so /boot points at the old kernel again",
                &[],
            ),
        ] {
            send(serde_json::json!({"event": "cleanup", "title": title, "state": "running"}));
            send(
                serde_json::json!({"event": "log", "line": hw("Cleanup: {step}", &[("step", &title)])}),
            );
            send(serde_json::json!({"event": "cleanup", "title": title, "state": "done"}));
        }
        send(serde_json::json!({
            "event": "done", "ok": false, "log": log, "reboot": false, "failed_step": 5,
            "error": format!(
                "{}: {why}",
                hw("step {n} failed: {step}", &[("n", &5), ("step", &steps[4])])
            ),
        }));
        let _ = tx.send(Msg::Exit(Some(1), true));
    } else {
        // Stays in the middle of step 5: the sender is never dropped.
        std::mem::forget(tx);
    }
    follow(ctx, Model::new(&[steps.to_vec()]), rx);
}

/// One step in the list of the running change.
struct StepRow {
    row: adw::ActionRow,
    /// The step's number, a spinner, a check mark or an error sign.
    mark: gtk::Stack,
    title: String,
    shown: RefCell<Option<(StepState, String)>>,
}

impl StepRow {
    fn new(number: usize, title: &str) -> Self {
        let row = adw::ActionRow::builder().use_markup(false).build();
        row.set_title(title);
        row.set_subtitle_lines(3);
        let mark = gtk::Stack::new();
        mark.set_valign(gtk::Align::Center);
        mark.set_size_request(24, 24);
        let n = gtk::Label::new(Some(&number.to_string()));
        n.add_css_class("dim-label");
        n.add_css_class("numeric");
        mark.add_named(&n, Some("waiting"));
        let spinner = gtk::Spinner::new();
        spinner.set_spinning(true);
        mark.add_named(&spinner, Some("running"));
        let done = icon("object-select-symbolic");
        done.add_css_class("success");
        mark.add_named(&done, Some("done"));
        let failed = icon("dialog-error-symbolic");
        failed.add_css_class("error");
        mark.add_named(&failed, Some("failed"));
        row.add_prefix(&mark);
        StepRow {
            row,
            mark,
            title: title.to_string(),
            shown: RefCell::new(None),
        }
    }

    fn show(&self, step: &progress::Step) {
        let subtitle = match (step.state, step.fraction) {
            (StepState::Running, Some(f)) if step.detail.is_empty() => {
                tr!("{percent} %", percent = format!("{:.0}", f * 100.0))
            }
            (StepState::Running, Some(f)) => tr!(
                "{percent} %, {detail}",
                percent = format!("{:.0}", f * 100.0),
                detail = step.detail
            ),
            (StepState::Running, None) => step.detail.clone(),
            // Why a step failed is shown in full above the list.
            _ => String::new(),
        };
        let now = Some((step.state, subtitle));
        if *self.shown.borrow() == now {
            return;
        }
        if let Some((state, subtitle)) = &now {
            self.mark.set_visible_child_name(match state {
                StepState::Waiting => "waiting",
                StepState::Running => "running",
                StepState::Done => "done",
                StepState::Failed => "failed",
            });
            self.row.set_subtitle(subtitle);
        }
        *self.shown.borrow_mut() = now;
    }
}

/// The dialog shown while a change runs and until its result is closed:
/// where it is, a progress bar, the steps and hwtool's output.
struct ApplyView {
    dialog: adw::Dialog,
    headline: gtk::Label,
    bar: gtk::ProgressBar,
    status: gtk::Label,
    /// The steps and the output, scrolled together.
    scroll: gtk::ScrolledWindow,
    body: gtk::Box,
    list: gtk::ListBox,
    rows: RefCell<Vec<StepRow>>,
    output: gtk::Expander,
    log: gtk::TextView,
    log_end: gtk::TextMark,
    /// Number of output lines already in `log`.
    logged: Cell<usize>,
    /// The running step the list was last scrolled to.
    at: Cell<Option<usize>>,
    close: gtk::Button,
    ended: Cell<bool>,
}

impl ApplyView {
    fn new(model: &Model) -> Self {
        let headline = gtk::Label::builder().xalign(0.0).wrap(true).build();
        headline.add_css_class("title-4");
        let bar = gtk::ProgressBar::new();
        bar.set_pulse_step(0.04);
        let status = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        status.add_css_class("dim-label");
        let top = gtk::Box::new(gtk::Orientation::Vertical, 10);
        top.set_margin_top(6);
        top.set_margin_bottom(12);
        top.set_margin_start(18);
        top.set_margin_end(18);
        top.append(&headline);
        top.append(&bar);
        top.append(&status);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("boxed-list");

        let log = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .build();
        log.add_css_class("plan");
        let buffer = log.buffer();
        let log_end = buffer.create_mark(None, &buffer.end_iter(), false);
        let log_scroll = gtk::ScrolledWindow::builder()
            .child(&log)
            .min_content_height(220)
            .max_content_height(220)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .margin_top(8)
            .build();
        log_scroll.add_css_class("card");
        let output = gtk::Expander::builder()
            .label(tr!("Output"))
            .child(&log_scroll)
            .build();

        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
        body.set_margin_top(6);
        body.set_margin_bottom(18);
        body.set_margin_start(18);
        body.set_margin_end(18);
        body.append(&list);
        body.append(&output);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&body)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();

        let close = gtk::Button::with_label(&tr!("Close"));
        close.set_sensitive(false);
        close.set_halign(gtk::Align::Center);
        close.set_margin_top(12);
        close.set_margin_bottom(12);
        close.add_css_class("pill");

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&top);
        content.append(&scroll);
        let header = adw::HeaderBar::new();
        header.set_show_start_title_buttons(false);
        header.set_show_end_title_buttons(false);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&content));
        view.add_bottom_bar(&close);
        // Room for the steps of a short plan; a long one scrolls.
        let steps = i32::try_from(model.steps.len()).unwrap_or(i32::MAX);
        let height = steps.saturating_mul(56).saturating_add(250).clamp(380, 720);
        let dialog = adw::Dialog::builder()
            .title(tr!("Applying the Change"))
            .content_width(640)
            .content_height(height)
            .can_close(false)
            .child(&view)
            .build();
        let d = dialog.downgrade();
        close.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.force_close();
            }
        });

        let v = ApplyView {
            dialog,
            headline,
            bar,
            status,
            scroll,
            body,
            list,
            rows: RefCell::new(Vec::new()),
            output,
            log,
            log_end,
            logged: Cell::new(0),
            at: Cell::new(None),
            close,
            ended: Cell::new(false),
        };
        v.show(model);
        v
    }

    /// Bring every widget in line with the model.
    fn show(&self, model: &Model) {
        // The steps, made again if hwtool's plan is not the list shown.
        let same = {
            let rows = self.rows.borrow();
            rows.len() == model.steps.len()
                && rows
                    .iter()
                    .zip(&model.steps)
                    .all(|(r, s)| r.title == s.title)
        };
        if !same {
            let mut rows = self.rows.borrow_mut();
            for r in rows.drain(..) {
                self.list.remove(&r.row);
            }
            for (i, s) in model.steps.iter().enumerate() {
                let r = StepRow::new(i + 1, &s.title);
                self.list.append(&r.row);
                rows.push(r);
            }
        }
        self.list.set_visible(!model.steps.is_empty());
        for (r, s) in self.rows.borrow().iter().zip(&model.steps) {
            r.show(s);
        }

        self.headline.set_label(&model.headline());
        let status = model.status();
        self.status
            .set_label(if status.is_empty() { " " } else { &status });
        if model.indeterminate() {
            self.bar.pulse();
        } else {
            self.bar.set_fraction(model.fraction());
        }

        // New output, and keep its end in view.
        let buffer = self.log.buffer();
        let from = self.logged.get();
        if model.log.len() > from {
            let mut text = model.log[from..].join("\n");
            text.push('\n');
            buffer.insert(&mut buffer.end_iter(), &text);
            self.logged.set(model.log.len());
            self.log.scroll_mark_onscreen(&self.log_end);
        }

        // Keep the running step in view.
        let running = model.running();
        if running.is_some() && running != self.at.get() {
            self.at.set(running);
            let rows = self.rows.borrow();
            if let Some(b) = running
                .and_then(|i| rows.get(i))
                .and_then(|r| r.row.compute_bounds(&self.body))
            {
                let top = f64::from(b.y());
                let bottom = top + f64::from(b.height());
                self.scroll
                    .vadjustment()
                    .clamp_page(top - 24.0, bottom + 24.0);
            }
        }

        if model.finished() && !self.ended.replace(true) {
            let failed = matches!(model.outcome, Outcome::Failed { .. });
            self.dialog.set_title(&match &model.outcome {
                Outcome::Failed { .. } if model.nothing_changed() => tr!("Nothing Was Changed"),
                Outcome::Failed { .. } => tr!("The Change Failed"),
                _ => tr!("Change Applied"),
            });
            // The result is read in full and can be copied.
            self.status.set_ellipsize(gtk::pango::EllipsizeMode::None);
            self.status.set_wrap(true);
            self.status.set_selectable(true);
            self.status.remove_css_class("dim-label");
            if failed {
                self.headline.add_css_class("error");
                self.output.set_expanded(true);
            }
            self.dialog.set_can_close(true);
            self.close.set_sensitive(true);
            self.close.add_css_class("suggested-action");
            self.close.grab_focus();
        }
    }
}

fn alert(ctx: &Ctx, heading: &str, body: &str) {
    let d = adw::AlertDialog::new(Some(heading), Some(body));
    d.add_response("close", &tr!("Close"));
    d.present(Some(&ctx.window));
}

// ---- building blocks ------------------------------------------------------

fn page_holder(ctx: &Ctx, name: &str) -> adw::Bin {
    ctx.pages
        .borrow()
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, b)| b.clone())
        .expect("page exists")
}

fn show(holder: &adw::Bin, child: &impl IsA<gtk::Widget>) {
    child.set_hexpand(true);
    child.set_vexpand(true);
    holder.set_child(Some(child));
}

fn group(title: &str, description: Option<&str>) -> adw::PreferencesGroup {
    let g = adw::PreferencesGroup::builder().title(title).build();
    if let Some(d) = description {
        g.set_description(Some(d));
    }
    g
}

fn row(title: &str, subtitle: &str) -> adw::ActionRow {
    let r = adw::ActionRow::builder().use_markup(false).build();
    r.set_title(title);
    if !subtitle.is_empty() {
        r.set_subtitle(subtitle);
    }
    r
}

/// A row that shows a value: dim title above, value below (GNOME Settings
/// "About" style).
fn info(title: &str, value: &str) -> adw::ActionRow {
    // use_markup first: values such as a kernel command line contain "<".
    let r = adw::ActionRow::builder().use_markup(false).build();
    r.set_title(title);
    r.set_subtitle(value);
    r.add_css_class("property");
    r
}

fn tag(text: &str, kind: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.add_css_class("tag");
    if !kind.is_empty() {
        l.add_css_class(kind);
    }
    l.set_valign(gtk::Align::Center);
    l
}

fn icon(name: &str) -> gtk::Image {
    gtk::Image::from_icon_name(name)
}

fn action_row(
    title: &str,
    subtitle: &str,
    label: &str,
    style: &str,
) -> (adw::ActionRow, gtk::Button) {
    let r = adw::ActionRow::builder().use_markup(false).build();
    r.set_title(title);
    if !subtitle.is_empty() {
        r.set_subtitle(subtitle);
    }
    let b = gtk::Button::with_label(label);
    b.set_valign(gtk::Align::Center);
    if !style.is_empty() {
        b.add_css_class(style);
    }
    r.add_suffix(&b);
    r.set_activatable_widget(Some(&b));
    (r, b)
}

fn status_page(icon_name: &str, title: &str, description: &str) -> adw::StatusPage {
    adw::StatusPage::builder()
        .icon_name(icon_name)
        .title(title)
        .description(glib::markup_escape_text(description).as_str())
        .build()
}

/// The page for an error: unknown board, missing files.
fn error_page(e: &str) -> adw::StatusPage {
    let e = strip_prefix(e);
    // hwtool's messages are in the locale's language: look for them as
    // hwtool shows them, and in English.
    let unknown = i18n::cli_gettext("cannot tell which board this is");
    let uefi = i18n::cli_gettext("UEFI image: {why}");
    let uefi_prefix = uefi.split("{why}").next().unwrap_or("").to_string();
    let why = e.strip_prefix("UEFI image: ").or_else(|| {
        (!uefi_prefix.is_empty())
            .then(|| e.strip_prefix(uefi_prefix.as_str()))
            .flatten()
    });
    if e.contains("cannot tell which board") || (!unknown.is_empty() && e.contains(&unknown)) {
        status_page(
            "dialog-question-symbolic",
            &tr!("Board Not Recognised"),
            &tr!(
                "Hardware Tool works on Roxora images for the boards Roxora supports \
                 (Radxa ROCK 4D, ArmSoM CM5-IO). It reads /etc/armbian-release, which \
                 the board support package installs.\n\n{error}",
                error = e
            ),
        )
    } else if let Some(why) = why {
        let mut why = why.trim_end_matches(['.', '\u{3002}']).to_string();
        if let Some(c) = why.get(0..1).filter(|c| c.is_ascii()) {
            why.replace_range(0..1, &c.to_uppercase());
        }
        status_page(
            "computer-symbolic",
            &tr!("Not Used on UEFI Images"),
            &tr!(
                "This system starts from UEFI firmware and GRUB. {why}.",
                why
            ),
        )
    } else {
        status_page("dialog-warning-symbolic", &tr!("Not Available"), &e)
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn size(v: &Value) -> String {
    let bytes = v.as_u64().unwrap_or(0) as f64;
    if bytes >= (1u64 << 30) as f64 {
        format!("{:.1} GiB", bytes / (1u64 << 30) as f64)
    } else {
        format!("{:.0} MiB", bytes / (1u64 << 20) as f64)
    }
}

/// "crw-rw----" -> "read and write for the group".
fn access_words(mode: &str) -> String {
    let m: Vec<char> = mode.chars().collect();
    if m.len() < 10 {
        return mode.to_string();
    }
    let group = match (m[4] == 'r', m[5] == 'w') {
        (true, true) => Some(tr!("read and write for the group")),
        (true, false) => Some(tr!("read only for the group")),
        (false, true) => Some(tr!("write only for the group")),
        _ => None,
    };
    let everyone = match (m[7] == 'r', m[8] == 'w') {
        (true, true) => Some(tr!("read and write for everyone")),
        (true, false) => Some(tr!("read only for everyone")),
        (false, true) => Some(tr!("write only for everyone")),
        _ => None,
    };
    let parts: Vec<String> = [group, everyone].into_iter().flatten().collect();
    if parts.is_empty() {
        tr!("owner only")
    } else {
        parts.join(&tr!(", "))
    }
}

fn kind_name(k: &str) -> String {
    match k {
        "sd" => tr!("SD card"),
        "emmc" => "eMMC".to_string(),
        "nvme" => tr!("NVMe drive"),
        "usb" => tr!("USB drive"),
        "sata" => tr!("SATA drive"),
        _ => tr!("Disk"),
    }
}

fn kind_icon(k: &str) -> &'static str {
    match k {
        "sd" => "drive-removable-media-symbolic",
        "emmc" | "nvme" => "drive-harddisk-solidstate-symbolic",
        "usb" => "drive-harddisk-usb-symbolic",
        _ => "drive-harddisk-symbolic",
    }
}

fn device_rows(g: &adw::PreferencesGroup, boot: &Value) {
    for d in boot["disks"].as_array().cloned().unwrap_or_default() {
        let r = row(
            &kind_name(s(&d, "kind")),
            &format!("{}, {}", s(&d, "path"), size(&d["size_bytes"])),
        );
        r.add_prefix(&icon(kind_icon(s(&d, "kind"))));
        if d["holds_root"].as_bool() == Some(true) {
            r.add_suffix(&tag(&tr!("Running system"), ""));
        }
        g.add(&r);
    }
    for m in boot["spi"].as_array().cloned().unwrap_or_default() {
        let r = row(
            &tr!("SPI flash"),
            &format!(
                "{}, {}, {}",
                s(&m, "path"),
                size(&m["size_bytes"]),
                s(&m, "label")
            ),
        );
        r.add_prefix(&icon("media-flash-symbolic"));
        g.add(&r);
    }
}

fn refresh(ctx: &Shared) {
    board_page(ctx);
    overlays_page(ctx);
    interfaces_page(ctx);
    kernel_page(ctx);
    boot_page(ctx);
    cpu_page(ctx);
    memory_page(ctx);
    devices_page(ctx);
    npu_page(ctx);
}

// ---- pages ----------------------------------------------------------------

fn board_page(ctx: &Shared) {
    let holder = page_holder(ctx, "board");
    let k = match json(ctx, &["kernel", "status"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    let b = &k["board"];
    let g = group(&tr!("Board"), None);
    g.add(&info(&tr!("Model"), s(b, "board_name")));
    g.add(&info(&tr!("Board name"), s(b, "board")));
    g.add(&info(&tr!("SoC"), &s(b, "soc").to_uppercase()));
    page.add(&g);
    let g = group(&tr!("Kernel"), None);
    g.add(&info(
        &tr!("Branch"),
        &if s(&k, "current").is_empty() {
            tr!("unknown")
        } else {
            s(&k, "current").to_string()
        },
    ));
    g.add(&info(&tr!("Kernel for the next boot"), s(&k, "kernel")));
    page.add(&g);
    let u = json(ctx, &["uefi", "status"]).ok();
    if let Some(u) = u.as_ref().filter(|u| u["uefi"].as_bool() == Some(true)) {
        uefi_group(&page, u);
    } else if let Ok(boot) = json(ctx, &["boot", "status"]) {
        let g = group(&tr!("Bootloader"), None);
        match boot["uboot"].as_object() {
            Some(u) => g.add(&info(
                &tr!("U-Boot package"),
                format!(
                    "{} {}",
                    u.get("package")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| tr!("unknown")),
                    u.get("version").and_then(Value::as_str).unwrap_or("")
                )
                .trim_end(),
            )),
            None => g.add(&info(&tr!("U-Boot package"), &tr!("none installed"))),
        }
        page.add(&g);
        let g = group(&tr!("Storage"), None);
        device_rows(&g, &boot);
        page.add(&g);
    }
    show(&holder, &page);
}

/// Value of a boot option, or boot.scr's default.
fn opt(be: &Value, key: &str) -> Option<String> {
    be["options"]
        .as_array()?
        .iter()
        .find(|o| s(o, "key") == key)
        .map(|o| {
            o["value"]
                .as_str()
                .or_else(|| o["default"].as_str())
                .unwrap_or("")
                .to_string()
        })
}

/// A boot option row: key, value when the page was built, current value.
type Field = (String, String, Box<dyn Fn() -> String>);

fn boot_options(ctx: &Shared, page: &adw::PreferencesPage, be: &Value) {
    let g = group(
        &tr!("Boot Options"),
        Some(&tr!("Settings in /boot/armbianEnv.txt that boot.scr reads. They take effect at the next boot.")),
    );
    let mut fields: Vec<Field> = Vec::new();
    if let Some(v) = opt(be, "verbosity") {
        let levels = ["0", "1", "2", "3", "4", "5", "6", "7"];
        let c = adw::ComboRow::builder()
            .title(tr!("Kernel log level"))
            .subtitle(tr!("0 is quiet, 7 shows everything"))
            .model(&gtk::StringList::new(&levels))
            .selected(levels.iter().position(|l| *l == v).unwrap_or(1) as u32)
            .build();
        g.add(&c);
        fields.push((
            "verbosity".into(),
            v,
            Box::new(move || levels[c.selected() as usize].to_string()),
        ));
    }
    if let Some(v) = opt(be, "console") {
        let values = ["both", "serial", "display"];
        let labels = [
            tr!("Serial and display"),
            tr!("Serial port"),
            tr!("Display"),
        ];
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let c = adw::ComboRow::builder()
            .title(tr!("Console"))
            .model(&gtk::StringList::new(&labels))
            .selected(values.iter().position(|l| *l == v).unwrap_or(0) as u32)
            .build();
        g.add(&c);
        fields.push((
            "console".into(),
            v,
            Box::new(move || values[c.selected() as usize].to_string()),
        ));
    }
    for (key, title, subtitle, on, off) in [
        (
            "bootlogo",
            tr!("Boot splash"),
            tr!("Show a logo instead of kernel messages"),
            "true",
            "false",
        ),
        (
            "earlycon",
            tr!("Early console"),
            tr!("Kernel messages from the first moment of boot"),
            "on",
            "off",
        ),
        (
            "docker_optimizations",
            tr!("Container options"),
            tr!("cgroup memory and cpuset options for Docker"),
            "on",
            "off",
        ),
    ] {
        if let Some(v) = opt(be, key) {
            let sw = adw::SwitchRow::builder()
                .title(title)
                .subtitle(subtitle)
                .active(v == on)
                .build();
            g.add(&sw);
            fields.push((
                key.into(),
                v,
                Box::new(move || if sw.is_active() { on } else { off }.to_string()),
            ));
        }
    }
    if let Some(v) = opt(be, "extraargs") {
        let e = adw::EntryRow::builder()
            .title(tr!("Extra kernel arguments"))
            .text(v.as_str())
            .build();
        g.add(&e);
        fields.push((
            "extraargs".into(),
            v,
            Box::new(move || e.text().to_string()),
        ));
    }
    if let Some(c) = be["cmdline"].as_str() {
        let r = info(&tr!("Kernel command line"), c);
        r.set_subtitle_lines(0);
        g.add(&r);
    }
    let (r, b) = action_row(
        &tr!("Apply boot options"),
        &tr!("Backs up armbianEnv.txt first"),
        &tr!("Apply"),
        "",
    );
    g.add(&r);
    page.add(&g);
    let ctx2 = ctx.clone();
    b.connect_clicked(move |_| {
        let cmds: Vec<Cmd> = fields
            .iter()
            .filter(|(_, was, now)| *was != now())
            .map(|(k, _, now)| {
                let mut c = Cmd::new(&["bootenv", "set"]);
                c.names.push(format!("{k}={}", now()));
                c
            })
            .collect();
        if cmds.is_empty() {
            ctx2.toasts
                .add_toast(adw::Toast::new(&tr!("No boot option was changed.")));
        } else {
            propose(&ctx2, &tr!("Change the Boot Options?"), cmds, false);
        }
    });
}

fn cpu_page(ctx: &Shared) {
    let holder = page_holder(ctx, "cpu");
    let st = match json(ctx, &["cpu", "show"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    for pol in st["policies"].as_array().cloned().unwrap_or_default() {
        let name = s(&pol, "name").to_string();
        let cpus: Vec<String> = pol["cpus"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_u64)
                    .map(|c| c.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let core = s(&pol, "core");
        let title = if core.is_empty() {
            tr!("CPUs {cpus}", cpus = cpus.join(", "))
        } else {
            tr!("{core} Cores", core)
        };
        let g = group(
            &title,
            Some(&tr!(
                "CPUs {cpus} ({name}). Now {min} MHz to {max} MHz, governor {governor}.",
                cpus = cpus.join(", "),
                name,
                min = pol["min_khz"].as_u64().unwrap_or(0) / 1000,
                max = pol["max_khz"].as_u64().unwrap_or(0) / 1000,
                governor = s(&pol, "governor")
            )),
        );
        let governors: Vec<String> = pol["governors"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let freqs: Vec<u64> = pol["frequencies_khz"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let gov_refs: Vec<&str> = governors.iter().map(String::as_str).collect();
        let gov = adw::ComboRow::builder()
            .title(tr!("Governor"))
            .model(&gtk::StringList::new(&gov_refs))
            .selected(
                governors
                    .iter()
                    .position(|g| g == s(&pol, "governor"))
                    .unwrap_or(0) as u32,
            )
            .build();
        let labels: Vec<String> = freqs.iter().map(|f| format!("{} MHz", f / 1000)).collect();
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let pos = |k: &str| {
            freqs
                .iter()
                .position(|f| Some(*f) == pol[k].as_u64())
                .unwrap_or(0) as u32
        };
        let min = adw::ComboRow::builder()
            .title(tr!("Lowest frequency"))
            .model(&gtk::StringList::new(&label_refs))
            .selected(pos("min_khz"))
            .build();
        let max = adw::ComboRow::builder()
            .title(tr!("Highest frequency"))
            .model(&gtk::StringList::new(&label_refs))
            .selected(pos("max_khz"))
            .build();
        g.add(&gov);
        if !freqs.is_empty() {
            g.add(&min);
            g.add(&max);
        }
        let (r, b) = action_row(
            &tr!("Apply"),
            &tr!("Now and at every boot"),
            &tr!("Apply"),
            "",
        );
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            let mut c = Cmd::new(&["cpu", "set", "--policy", &name]);
            if let Some(g) = governors.get(gov.selected() as usize) {
                c.args.push("--governor".into());
                c.args.push(g.clone());
            }
            if let (Some(lo), Some(hi)) = (
                freqs.get(min.selected() as usize),
                freqs.get(max.selected() as usize),
            ) {
                c.args.extend([
                    "--min".into(),
                    lo.to_string(),
                    "--max".into(),
                    hi.to_string(),
                ]);
            }
            propose(&ctx2, &tr!("Change the CPU Frequency?"), vec![c], false);
        });
    }
    if st["persistent"].as_bool() == Some(true) {
        let g = group("", None);
        let (r, b) = action_row(
            &tr!("Settings applied at boot"),
            "/etc/hwtool/cpufreq.conf",
            &tr!("Reset"),
            "destructive-action",
        );
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            propose(
                &ctx2,
                &tr!("Reset the CPU Frequency?"),
                vec![Cmd::new(&["cpu", "reset"])],
                true,
            );
        });
    }
    show(&holder, &page);
}

fn overlays_page(ctx: &Shared) {
    let holder = page_holder(ctx, "overlays");
    let st = match json(ctx, &["overlays", "list"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let prefixes: Vec<&str> = st["overlay_prefix"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let list = st["overlays"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        let sp = status_page(
            "view-list-symbolic",
            &tr!("No Overlays for This Board"),
            &tr!(
                "The installed device tree package has no overlays with the prefix {prefixes}. \
                 You can add your own from a .dts or .dtso file.",
                prefixes = prefixes.join(&tr!(" or "))
            ),
        );
        let add = gtk::Button::with_label(&tr!("Add Overlay…"));
        add.add_css_class("pill");
        add.add_css_class("suggested-action");
        add.set_halign(gtk::Align::Center);
        let ctx2 = ctx.clone();
        add.connect_clicked(move |_| choose_overlay(&ctx2));
        sp.set_child(Some(&add));
        show(&holder, &sp);
        return;
    }
    let page = adw::PreferencesPage::new();
    let g = group(
        &tr!("Overlays"),
        Some(&tr!("Overlays change the device tree the kernel starts with, for example to turn on a UART or I2C bus. U-Boot applies them at the next boot.")),
    );
    let switches: Rc<RefCell<Vec<(String, bool, adw::SwitchRow)>>> =
        Rc::new(RefCell::new(Vec::new()));
    for o in &list {
        let name = s(o, "name").to_string();
        let enabled = o["enabled"].as_bool().unwrap_or(false);
        let r = adw::SwitchRow::builder()
            .title(name.as_str())
            .subtitle(s(o, "file"))
            .use_markup(false)
            .active(enabled)
            .build();
        if o["kind"] == "user" {
            let rm = gtk::Button::from_icon_name("user-trash-symbolic");
            rm.set_valign(gtk::Align::Center);
            rm.add_css_class("flat");
            rm.set_tooltip_text(Some(&tr!("Remove this user overlay")));
            let ctx2 = ctx.clone();
            let n = name.clone();
            rm.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Remove the User Overlay?"),
                    vec![Cmd {
                        names: vec![n.clone()],
                        ..Cmd::new(&["overlays", "remove"])
                    }],
                    true,
                );
            });
            r.add_suffix(&tag(&tr!("User"), ""));
            r.add_suffix(&rm);
        }
        g.add(&r);
        switches.borrow_mut().push((name, enabled, r));
    }
    page.add(&g);
    let missing = st["missing"].as_array().cloned().unwrap_or_default();
    if !missing.is_empty() {
        let g = group(
            &tr!("Enabled but Missing"),
            Some(&tr!("boot.scr skips these: no file exists for them.")),
        );
        for m in missing {
            let r = row(m.as_str().unwrap_or(""), "");
            r.add_prefix(&icon("dialog-warning-symbolic"));
            g.add(&r);
        }
        page.add(&g);
    }
    let g = group("", None);
    let (r, add) = action_row(
        &tr!("Add an overlay"),
        &tr!("Compile a .dts or .dtso file and enable it"),
        &tr!("Add…"),
        "",
    );
    g.add(&r);
    let ctx2 = ctx.clone();
    add.connect_clicked(move |_| choose_overlay(&ctx2));
    let (r, b) = action_row(
        &tr!("Apply changes"),
        &tr!(
            "Prefixes: {prefixes}. Takes effect after a reboot.",
            prefixes = prefixes.join(" ")
        ),
        &tr!("Apply"),
        "suggested-action",
    );
    g.add(&r);
    page.add(&g);
    let ctx2 = ctx.clone();
    b.connect_clicked(move |_| {
        let mut on = Vec::new();
        let mut off = Vec::new();
        for (name, was, sw) in switches.borrow().iter() {
            match (was, sw.is_active()) {
                (false, true) => on.push(name.clone()),
                (true, false) => off.push(name.clone()),
                _ => {}
            }
        }
        let mut cmds = Vec::new();
        if !on.is_empty() {
            cmds.push(Cmd {
                names: on,
                ..Cmd::new(&["overlays", "enable"])
            });
        }
        if !off.is_empty() {
            cmds.push(Cmd {
                names: off,
                ..Cmd::new(&["overlays", "disable"])
            });
        }
        if cmds.is_empty() {
            ctx2.toasts
                .add_toast(adw::Toast::new(&tr!("No overlay was turned on or off.")));
        } else {
            propose(&ctx2, &tr!("Change Overlays?"), cmds, false);
        }
    });
    show(&holder, &page);
}

fn choose_overlay(ctx: &Shared) {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(&tr!("Device tree overlay sources")));
    filter.add_pattern("*.dts");
    filter.add_pattern("*.dtso");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    let dialog = gtk::FileDialog::builder()
        .title(tr!("Add an Overlay"))
        .filters(&filters)
        .modal(true)
        .build();
    let ctx2 = ctx.clone();
    dialog.open(Some(&ctx.window), gio::Cancellable::NONE, move |res| {
        if let Ok(file) = res {
            if let Some(path) = file.path() {
                let mut c = Cmd::new(&["overlays", "add"]);
                c.names.push(path.display().to_string());
                propose(&ctx2, &tr!("Add the Overlay?"), vec![c], false);
            }
        }
    });
}

fn kernel_page(ctx: &Shared) {
    let holder = page_holder(ctx, "kernel");
    let st = match json(ctx, &["kernel", "status"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    let current = s(&st, "current").to_string();
    let g = group(
        &tr!("Branches"),
        Some(&tr!(
            "A branch is a kernel, its device tree and its U-Boot, from the Armbian repository."
        )),
    );
    let mut others = Vec::new();
    for br in st["branches"].as_array().cloned().unwrap_or_default() {
        let name = s(&br, "branch").to_string();
        let installed = br["installed"].as_array().cloned().unwrap_or_default();
        let e = adw::ExpanderRow::builder()
            .title(name.as_str())
            .subtitle(if name == current {
                tr!("In use, kernel {kernel}", kernel = s(&st, "kernel"))
            } else if installed.is_empty() {
                tr!("Not installed")
            } else {
                tr!("Installed, not in use")
            })
            .build();
        if name == current {
            e.add_suffix(&tag(&tr!("In use"), ""));
        }
        let names: Vec<String> = br["packages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        for p in &installed {
            e.add_row(&row(s(p, "name"), s(p, "version")));
        }
        for n in names
            .iter()
            .filter(|n| !installed.iter().any(|p| s(p, "name") == n.as_str()))
        {
            e.add_row(&row(n, &tr!("not installed")));
        }
        g.add(&e);
        if name != current {
            others.push(name);
        }
    }
    page.add(&g);

    if !others.is_empty() {
        let g = group(
            &tr!("Switch Branch"),
            Some(&tr!("Installs the other branch's packages, removes the old kernel packages and keeps them as files so you can go back. The bootloader on the boot device is not rewritten.")),
        );
        let refs: Vec<&str> = others.iter().map(String::as_str).collect();
        let combo = adw::ComboRow::builder()
            .title(tr!("Branch"))
            .model(&gtk::StringList::new(&refs))
            .build();
        let keep = adw::SwitchRow::builder()
            .title(tr!("Keep the old kernel installed"))
            .subtitle(tr!(
                "Lets you boot the old kernel again by hand if the new one does not start"
            ))
            .build();
        let (r, b) = action_row(&tr!("Switch"), &tr!("Needs a reboot"), &tr!("Switch"), "");
        g.add(&combo);
        g.add(&keep);
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            if let Some(br) = others.get(combo.selected() as usize) {
                let mut c = Cmd::new(&["kernel", "switch"]);
                if keep.is_active() {
                    c.args.push("--keep-old".into());
                }
                c.names.push(br.clone());
                propose(
                    &ctx2,
                    &tr!("Switch to the {branch} Kernel?", branch = br),
                    vec![c],
                    false,
                );
            }
        });
    }

    if let Some(h) = st["history"].as_array().and_then(|a| a.last()) {
        let pending = s(h, "state") == "pending";
        let g = group(&tr!("Previous Branch"), None);
        let (r, b) = action_row(
            &match h["from_branch"].as_str() {
                Some(from) => tr!("Go back to {branch}", branch = from),
                None => tr!("Go back to the previous branch"),
            },
            &if pending {
                tr!(
                    "The last switch, to {branch}, did not finish",
                    branch = s(h, "to_branch")
                )
            } else {
                tr!(
                    "Last switch: {from} to {to}",
                    from = s(h, "from_branch"),
                    to = s(h, "to_branch")
                )
            },
            &tr!("Revert"),
            "",
        );
        if pending {
            r.add_prefix(&icon("dialog-warning-symbolic"));
        }
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            propose(
                &ctx2,
                &tr!("Revert the Kernel Branch?"),
                vec![Cmd::new(&["kernel", "revert"])],
                false,
            );
        });
    }
    // Headers and hold.
    let current_branch = current.clone();
    let headers_installed = st["branches"]
        .as_array()
        .and_then(|a| a.iter().find(|b| s(b, "branch") == current_branch))
        .and_then(|b| b["installed"].as_array())
        .and_then(|a| {
            a.iter()
                .find(|p| s(p, "name").starts_with("linux-headers-"))
        })
        .map(|p| format!("{} {}", s(p, "name"), s(p, "version")));
    let dkms: Vec<&str> = st["dkms"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let g = group(
        &tr!("Kernel Headers"),
        Some(&tr!("DKMS needs the headers of the running kernel to build its modules for each new kernel.")),
    );
    if !dkms.is_empty() {
        g.add(&info(&tr!("DKMS modules"), &dkms.join(", ")));
    }
    let (r, b) = match &headers_installed {
        Some(v) => action_row(
            &tr!("Kernel headers"),
            v,
            &tr!("Remove"),
            "destructive-action",
        ),
        None => action_row(
            &tr!("Kernel headers"),
            &tr!("Not installed"),
            &tr!("Install"),
            "",
        ),
    };
    g.add(&r);
    let install = headers_installed.is_none();
    let ctx2 = ctx.clone();
    b.connect_clicked(move |_| {
        let c = Cmd::new(&[
            "kernel",
            "headers",
            if install { "install" } else { "remove" },
        ]);
        propose(
            &ctx2,
            &if install {
                tr!("Install the Kernel Headers?")
            } else {
                tr!("Remove the Kernel Headers?")
            },
            vec![c],
            !install,
        );
    });
    page.add(&g);

    let held: Vec<&str> = st["held"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let g = group(
        &tr!("Updates"),
        Some(&tr!("Holding keeps apt from upgrading the kernel, device tree, U-Boot and firmware packages. Kernel security fixes do not arrive while they are held.")),
    );
    let (r, b) = if held.is_empty() {
        action_row(
            &tr!("Kernel packages"),
            &tr!("Upgraded by apt"),
            &tr!("Hold"),
            "",
        )
    } else {
        let r = action_row(
            &tr!("Kernel packages"),
            &tr!("Held: {packages}", packages = held.join(", ")),
            &tr!("Release"),
            "",
        );
        r.0.add_prefix(&icon("changes-prevent-symbolic"));
        r
    };
    g.add(&r);
    let hold = held.is_empty();
    let ctx2 = ctx.clone();
    b.connect_clicked(move |_| {
        let c = Cmd::new(&["kernel", if hold { "hold" } else { "unhold" }]);
        propose(
            &ctx2,
            &if hold {
                tr!("Hold the Kernel Packages?")
            } else {
                tr!("Release the Kernel Packages?")
            },
            vec![c],
            false,
        );
    });
    page.add(&g);
    show(&holder, &page);
}

fn boot_page(ctx: &Shared) {
    let holder = page_holder(ctx, "boot");
    let st = match json(ctx, &["boot", "status"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    if let Ok(be) = json(ctx, &["bootenv", "show"]) {
        boot_options(ctx, &page, &be);
    }
    let g = group(&tr!("Devices"), None);
    device_rows(&g, &st);
    page.add(&g);
    let missing = st["missing"].as_array().cloned().unwrap_or_default();
    if !missing.is_empty() {
        let g = group(&tr!("Not Available"), None);
        for m in missing {
            let r = row(m.as_str().unwrap_or(""), "");
            r.set_title_lines(0);
            r.add_prefix(&icon("dialog-information-symbolic"));
            g.add(&r);
        }
        page.add(&g);
    }

    if let Some(u) = json(ctx, &["uefi", "status"])
        .ok()
        .filter(|u| u["uefi"].as_bool() == Some(true))
    {
        // No U-Boot, boot script or migration on a UEFI image.
        uefi_group(&page, &u);
        show(&holder, &page);
        return;
    }
    bootloader_groups(ctx, &page);

    let disks = st["disks"].as_array().cloned().unwrap_or_default();
    let spi = st["spi"].as_array().cloned().unwrap_or_default();

    let mut targets: Vec<(String, String)> = Vec::new();
    if !spi.is_empty() {
        targets.push(("spi".into(), tr!("SPI flash")));
    }
    for d in &disks {
        let p = s(d, "path");
        if p.starts_with("/dev/mmcblk") {
            targets.push((p.to_string(), format!("{p} ({})", kind_name(s(d, "kind")))));
        }
    }
    if !targets.is_empty() && st["uboot"].is_object() {
        let g = group(
            &tr!("Write the Bootloader"),
            Some(&tr!("Writes U-Boot from the installed U-Boot package with the package's own writer. If the write is interrupted the board may need recovery in Maskrom mode.")),
        );
        let labels: Vec<&str> = targets.iter().map(|t| t.1.as_str()).collect();
        let combo = adw::ComboRow::builder()
            .title(tr!("Write to"))
            .model(&gtk::StringList::new(&labels))
            .build();
        let booted = adw::SwitchRow::builder()
            .title(tr!("Allow the device the system runs from"))
            .subtitle(tr!("Replaces the bootloader this system starts with"))
            .build();
        let (r, b) = action_row(
            &tr!("Write bootloader"),
            "",
            &tr!("Write"),
            "destructive-action",
        );
        g.add(&combo);
        g.add(&booted);
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            if let Some((t, _)) = targets.get(combo.selected() as usize) {
                let mut c = Cmd::new(&["boot", "write-bootloader", "--target", t]);
                if booted.is_active() {
                    c.args.push("--allow-booted-device".into());
                }
                propose(&ctx2, &tr!("Write the Bootloader?"), vec![c], true);
            }
        });
    }

    let dests: Vec<String> = disks
        .iter()
        .filter(|d| d["holds_root"].as_bool() != Some(true))
        .filter(|d| {
            matches!(
                d["kind"].as_str(),
                Some("emmc") | Some("nvme") | Some("usb") | Some("sata")
            )
        })
        .filter_map(|d| d["path"].as_str().map(str::to_string))
        .collect();
    if !dests.is_empty() {
        let g = group(
            &tr!("Move the System"),
            Some(&tr!("Erases the chosen drive, copies the running system to it and makes it bootable. The SD card is not changed. USB drives need U-Boot in SPI flash.")),
        );
        let refs: Vec<&str> = dests.iter().map(String::as_str).collect();
        let combo = adw::ComboRow::builder()
            .title(tr!("Copy to"))
            .model(&gtk::StringList::new(&refs))
            .build();
        let spi_too = adw::SwitchRow::builder()
            .title(tr!("Also write U-Boot to SPI flash"))
            .subtitle(tr!("For NVMe: U-Boot in SPI flash then starts the drive"))
            .sensitive(!spi.is_empty())
            .build();
        let (r, b) = action_row(
            &tr!("Erase and copy"),
            &tr!("Everything on the chosen drive is lost"),
            &tr!("Erase"),
            "destructive-action",
        );
        g.add(&combo);
        g.add(&spi_too);
        g.add(&r);
        page.add(&g);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            if let Some(t) = dests.get(combo.selected() as usize) {
                let mut c = Cmd::new(&["boot", "migrate", "--target", t]);
                if spi_too.is_active() {
                    c.args.push("--write-spi".into());
                }
                propose(
                    &ctx2,
                    &tr!("Erase {device} and Copy the System?", device = t),
                    vec![c],
                    true,
                );
            }
        });
    }
    show(&holder, &page);
}

fn npu_page(ctx: &Shared) {
    let holder = page_holder(ctx, "npu");
    let st = match json(ctx, &["npu", "status"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    let ready = st["ready"].as_bool() == Some(true);
    let g = group(&tr!("NPU"), None);
    let verdict = row(s(&st, "verdict"), "");
    verdict.set_title_lines(0);
    verdict.add_prefix(&icon(if ready {
        "emblem-ok-symbolic"
    } else {
        "dialog-information-symbolic"
    }));
    g.add(&verdict);
    let or_unknown = |k: &str| {
        if s(&st, k).is_empty() {
            tr!("unknown")
        } else {
            s(&st, k).to_string()
        }
    };
    g.add(&info(
        &tr!("Kernel"),
        &tr!(
            "{kernel} (branch {branch})",
            kernel = or_unknown("kernel"),
            branch = or_unknown("branch")
        ),
    ));
    if !s(&st, "running_kernel").is_empty() {
        g.add(&info(&tr!("Running now"), s(&st, "running_kernel")));
    }
    page.add(&g);

    let g = group(&tr!("Driver and Device"), None);
    for (key, title) in [
        ("rocket", tr!("rocket (mainline)")),
        ("rknpu", tr!("rknpu (vendor)")),
    ] {
        let d = &st[key];
        let available = !d["module_file"].is_null() || d["builtin"].as_bool() == Some(true);
        if key == "rknpu" && !available && d["loaded"].as_bool() != Some(true) {
            continue;
        }
        let r = row(
            &title,
            &if !d["module_file"].is_null() {
                s(d, "module_file").to_string()
            } else if d["builtin"].as_bool() == Some(true) {
                tr!("built into the kernel")
            } else {
                tr!("not in this kernel")
            },
        );
        r.add_suffix(&if d["loaded"].as_bool() == Some(true) {
            tag(&tr!("Loaded"), "success")
        } else {
            tag(&tr!("Not loaded"), "warning")
        });
        g.add(&r);
    }
    let nodes = st["nodes"].as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        g.add(&row(&tr!("NPU core"), &tr!("None in the device tree")));
    }
    for n in &nodes {
        let compat: Vec<&str> = n["compatible"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let r = row(
            &tr!("NPU core"),
            &format!("{}, {}", s(n, "path"), compat.join(" ")),
        );
        let on = matches!(s(n, "status"), "okay" | "ok");
        r.add_suffix(&tag(s(n, "status"), if on { "success" } else { "warning" }));
        g.add(&r);
    }
    let accel = st["accel"].as_array().cloned().unwrap_or_default();
    if accel.is_empty() {
        g.add(&row(&tr!("Accelerator device"), &tr!("None in /dev/accel")));
    }
    for a in &accel {
        g.add(&row(
            &tr!("Accelerator device"),
            &format!(
                "{}, {}:{}, {}",
                s(a, "path"),
                s(a, "owner"),
                s(a, "group"),
                access_words(s(a, "mode"))
            ),
        ));
    }
    page.add(&g);

    let c = &st["charsiu"];
    let installed = c["installed"].as_str().map(str::to_string);
    let g = group(
        "charsiu",
        Some(&tr!("charsiu runs language models on the NPU through the rocket driver. Models are not part of the package: fetch one with charsiu pull.")),
    );
    g.add(&info(
        &tr!("Available"),
        &match (c["candidate"].as_str(), c["origin"].as_str()) {
            (Some(v), Some(o)) => tr!("{version} from {origin}", version = v, origin = o),
            (Some(v), None) => v.to_string(),
            _ => tr!("no package in the configured repositories"),
        },
    ));
    match installed {
        Some(v) => {
            let (r, b) = action_row(
                &tr!("charsiu {version} is installed", version = v),
                "",
                &tr!("Remove"),
                "destructive-action",
            );
            g.add(&r);
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Remove charsiu?"),
                    vec![Cmd::new(&["npu", "remove-charsiu"])],
                    true,
                );
            });
        }
        None => {
            let npu_ok = st["can_install"].as_bool() == Some(true);
            let can = npu_ok && !c["candidate"].is_null();
            let (r, b) = action_row(
                &tr!("Install charsiu"),
                &if can {
                    tr!("From the Armbian repository, with apt")
                } else if !npu_ok {
                    s(&st, "verdict").to_string()
                } else {
                    tr!("apt has no charsiu package: is the Armbian repository enabled?")
                },
                &tr!("Install"),
                "suggested-action",
            );
            b.set_sensitive(can);
            g.add(&r);
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Install charsiu?"),
                    vec![Cmd::new(&["npu", "install-charsiu"])],
                    false,
                );
            });
        }
    }
    page.add(&g);
    show(&holder, &page);
}

/// Read state that needs root (the boot media) through pkexec, then call
/// `done` with hwtool's JSON.
fn privileged_json(
    ctx: &Shared,
    args: &[&str],
    done: impl FnOnce(Result<Value, String>) + 'static,
) {
    let mut argv: Vec<String> = Vec::new();
    if ctx.pkexec {
        argv.push("pkexec".into());
    }
    argv.extend(base_args(ctx));
    argv.push("--json".into());
    argv.extend(args.iter().map(|s| s.to_string()));
    glib::spawn_future_local(async move {
        let os: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
        let r = match gio::Subprocess::newv(
            &os,
            gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
        ) {
            Err(e) => Err(e.to_string()),
            Ok(p) => match p.communicate_utf8_future(None).await {
                Err(e) => Err(e.to_string()),
                Ok((out, _)) if p.exit_status() == 0 => {
                    serde_json::from_str(out.as_deref().unwrap_or("")).map_err(|e| e.to_string())
                }
                Ok((_, err)) => Err(strip_prefix(err.as_deref().unwrap_or("").trim())),
            },
        };
        done(r);
    });
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn note_row(text: &str) -> adw::ActionRow {
    let r = row(text, "");
    r.set_title_lines(0);
    r.add_prefix(&icon("dialog-information-symbolic"));
    r
}

// ---- pin header -----------------------------------------------------------

fn interfaces_page(ctx: &Shared) {
    let holder = page_holder(ctx, "interfaces");
    let st = match json(ctx, &["interfaces", "list"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    let list = st["interfaces"].as_array().cloned().unwrap_or_default();
    let intro = group(
        "",
        Some(&tr!("Functions of the 40-pin header. Each one is a device tree overlay that boot.scr applies at the next boot. Functions that share pins cannot be on together.")),
    );
    page.add(&intro);
    for (kind, title) in [
        ("i2c", "I2C"),
        ("spi", "SPI"),
        ("uart", "UART"),
        ("pwm", "PWM"),
        ("w1", "1-Wire"),
    ] {
        let items: Vec<&Value> = list.iter().filter(|i| s(i, "kind") == kind).collect();
        if items.is_empty() {
            continue;
        }
        let g = group(title, None);
        for i in items {
            let name = s(i, "name").to_string();
            let pins: Vec<String> = i["pins"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|p| format!("{} {}", p["pin"].as_u64().unwrap_or(0), s(p, "signal")))
                .collect();
            let blocked: Vec<String> = strings(&i["blocked_by"])
                .iter()
                .map(|b| {
                    list.iter()
                        .find(|o| s(o, "name") == b)
                        .map(|o| s(o, "title").to_string())
                        .unwrap_or_else(|| b.clone())
                })
                .collect();
            let on = i["enabled"].as_bool() == Some(true);
            let mut sub = tr!("Pins {pins}", pins = pins.join(", "));
            if !blocked.is_empty() && !on {
                sub.push('\n');
                sub.push_str(&tr!(
                    "In use by {functions}",
                    functions = blocked.join(", ")
                ));
            }
            let r = adw::SwitchRow::builder()
                .title(s(i, "title"))
                .subtitle(&sub)
                .subtitle_lines(0)
                .use_markup(false)
                .active(on)
                .sensitive(on || blocked.is_empty())
                .build();
            let ctx2 = ctx.clone();
            r.connect_active_notify(move |r| {
                let want = r.is_active();
                if want == on {
                    return;
                }
                let mut c = Cmd::new(&["interfaces", if want { "enable" } else { "disable" }]);
                c.names.push(name.clone());
                let r2 = r.clone();
                propose_or(
                    &ctx2,
                    &if want {
                        tr!("Turn On This Function?")
                    } else {
                        tr!("Turn Off This Function?")
                    },
                    vec![c],
                    false,
                    move || r2.set_active(on),
                );
            });
            g.add(&r);
        }
        page.add(&g);
    }
    let busy = st["busy"].as_array().cloned().unwrap_or_default();
    if !busy.is_empty() {
        let g = group(
            &tr!("Used by the Board"),
            Some(&tr!(
                "These pins are taken by the board itself and are not offered."
            )),
        );
        for b in busy {
            let pin = b[0].as_u64().unwrap_or(0);
            g.add(&info(&tr!("Pin {pin}", pin), b[1].as_str().unwrap_or("")));
        }
        page.add(&g);
    }
    show(&holder, &page);
}

// ---- memory ---------------------------------------------------------------

fn memory_page(ctx: &Shared) {
    let holder = page_holder(ctx, "memory");
    let st = match json(ctx, &["swap", "show"]) {
        Ok(v) => v,
        Err(e) => {
            show(&holder, &error_page(&e));
            return;
        }
    };
    let page = adw::PreferencesPage::new();
    let g = group(&tr!("Memory"), None);
    g.add(&info(&tr!("Installed"), &size(&st["mem_total_bytes"])));
    g.add(&info(
        &tr!("Available now"),
        &size(&st["mem_available_bytes"]),
    ));
    page.add(&g);

    let g = group(
        &tr!("Swap"),
        Some(&tr!("Swap in use now. zram keeps compressed memory in memory and is used before the swap file.")),
    );
    let active = st["active"].as_array().cloned().unwrap_or_default();
    if active.is_empty() {
        g.add(&row(&tr!("No swap in use"), ""));
    }
    for a in &active {
        let name = s(a, "name");
        let r = row(
            &if name.starts_with("/dev/zram") {
                tr!("Compressed memory (zram)")
            } else {
                name.to_string()
            },
            &tr!(
                "{size}, {used} used, priority {priority}",
                size = size(&a["size_bytes"]),
                used = size(&a["used_bytes"]),
                priority = a["priority"].as_i64().unwrap_or(0)
            ),
        );
        g.add(&r);
    }
    page.add(&g);

    let file = s(&st, "file").to_string();
    let exists = st["file_bytes"].is_u64();
    let g = group(
        &tr!("Swap File"),
        Some(&tr!(
            "{file}, made by cloud-init at the first boot. The size can be up to twice the memory and must leave a quarter of the system drive free.",
            file
        )),
    );
    g.add(&info(
        &tr!("Size"),
        &if exists {
            size(&st["file_bytes"])
        } else {
            tr!("No swap file")
        },
    ));
    let mem = st["mem_total_bytes"].as_u64().unwrap_or(0);
    let mut choices: Vec<u64> = [256u64, 512, 1024, 2048, 4096, 8192]
        .iter()
        .map(|m| m << 20)
        .filter(|b| mem == 0 || *b <= 2 * mem)
        .collect();
    if let Some(cur) = st["file_bytes"].as_u64() {
        if !choices.contains(&cur) {
            choices.push(cur);
            choices.sort();
        }
    }
    let labels: Vec<String> = choices.iter().map(|b| size(&Value::from(*b))).collect();
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let combo = adw::ComboRow::builder()
        .title(if exists { tr!("New size") } else { tr!("Size") })
        .model(&gtk::StringList::new(&refs))
        .selected(
            st["file_bytes"]
                .as_u64()
                .and_then(|c| choices.iter().position(|b| *b == c))
                .or_else(|| choices.iter().position(|b| *b == 1 << 30))
                .unwrap_or(0) as u32,
        )
        .build();
    g.add(&combo);
    let (r, b) = action_row(
        &if exists {
            tr!("Resize the swap file")
        } else {
            tr!("Make a swap file")
        },
        &tr!("Now and at every boot"),
        &if exists { tr!("Resize") } else { tr!("Make") },
        "",
    );
    g.add(&r);
    let ctx2 = ctx.clone();
    b.connect_clicked(move |_| {
        if let Some(bytes) = choices.get(combo.selected() as usize) {
            let c = Cmd::new(&["swap", "set", &format!("{}M", bytes >> 20)]);
            propose(&ctx2, &tr!("Change the Swap File?"), vec![c], false);
        }
    });
    if exists || !st["fstab_line"].is_null() {
        let (r, b) = action_row(
            &tr!("Remove the swap file"),
            &tr!("Stops swapping to it and deletes it"),
            &tr!("Remove"),
            "destructive-action",
        );
        g.add(&r);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            propose(
                &ctx2,
                &tr!("Remove the Swap File?"),
                vec![Cmd::new(&["swap", "off"])],
                true,
            );
        });
    }
    page.add(&g);

    if let Some(cur) = st["swappiness"].as_u64() {
        let g = group(
            &tr!("Swappiness"),
            Some(&tr!(
                "How readily the kernel moves memory to swap, 0 to 200. The default is 60."
            )),
        );
        let spin = adw::SpinRow::with_range(0.0, 200.0, 10.0);
        spin.set_title("vm.swappiness");
        spin.set_value(cur as f64);
        g.add(&spin);
        let (r, b) = action_row(
            &tr!("Apply"),
            &tr!("Now and at every boot"),
            &tr!("Apply"),
            "",
        );
        g.add(&r);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            let v = (spin.value() as u32).to_string();
            propose(
                &ctx2,
                &tr!("Change the Swappiness?"),
                vec![Cmd::new(&["swap", "swappiness", &v])],
                false,
            );
        });
        page.add(&g);
    }
    show(&holder, &page);
}

// ---- devices: LEDs, Wi-Fi, temperatures -----------------------------------------

fn devices_page(ctx: &Shared) {
    let holder = page_holder(ctx, "devices");
    let page = adw::PreferencesPage::new();
    match json(ctx, &["leds", "list"]) {
        Ok(st) => {
            let g = group(
                &tr!("LEDs"),
                Some(&if st["armbian_led_state"].as_bool() == Some(true) {
                    tr!("What makes each LED light up. Kept across reboots by armbian-led-state.")
                } else {
                    tr!("What makes each LED light up. Kept across reboots by hwtool.")
                }),
            );
            for l in st["leds"].as_array().cloned().unwrap_or_default() {
                let name = s(&l, "name").to_string();
                let triggers = strings(&l["triggers"]);
                let refs: Vec<&str> = triggers.iter().map(String::as_str).collect();
                let cur = triggers
                    .iter()
                    .position(|t| t == s(&l, "trigger"))
                    .unwrap_or(0) as u32;
                let combo = adw::ComboRow::builder()
                    .title(&name)
                    .use_markup(false)
                    .model(&gtk::StringList::new(&refs))
                    .enable_search(triggers.len() > 8)
                    .selected(cur)
                    .build();
                let ctx2 = ctx.clone();
                combo.connect_selected_notify(move |c| {
                    if c.selected() == cur {
                        return;
                    }
                    let Some(t) = triggers.get(c.selected() as usize) else {
                        return;
                    };
                    let mut cmd = Cmd::new(&["leds", "set"]);
                    cmd.names = vec![name.clone(), t.clone()];
                    let c2 = c.clone();
                    propose_or(
                        &ctx2,
                        &tr!("Change the LED?"),
                        vec![cmd],
                        false,
                        move || c2.set_selected(cur),
                    );
                });
                g.add(&combo);
            }
            page.add(&g);
        }
        Err(e) => {
            let g = group(&tr!("LEDs"), None);
            g.add(&note_row(&strip_prefix(&e)));
            page.add(&g);
        }
    }

    if let Ok(st) = json(ctx, &["fan", "show"]) {
        let g = group(&tr!("Temperatures"), None);
        for z in st["zones"].as_array().cloned().unwrap_or_default() {
            let trips: Vec<String> = z["trips"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|t| {
                    tr!(
                        "{kind} at {temp} °C",
                        kind = s(t, "kind"),
                        temp = format!("{:.0}", t["temp_mc"].as_i64().unwrap_or(0) as f64 / 1000.0)
                    )
                })
                .collect();
            let r = row(
                &zone_name(s(&z, "kind")),
                &if trips.is_empty() {
                    String::new()
                } else {
                    tr!("Trips: {trips}", trips = trips.join(&tr!(", ")))
                },
            );
            r.set_subtitle_lines(0);
            r.add_suffix(&gtk::Label::new(Some(
                &z["temp_mc"]
                    .as_i64()
                    .map(|t| format!("{:.1} °C", t as f64 / 1000.0))
                    .unwrap_or_else(|| tr!("unknown")),
            )));
            g.add(&r);
        }
        // The note on trip temperatures, in any language: it names the
        // kernel option.
        if let Some(n) = strings(&st["notes"])
            .iter()
            .find(|n| n.contains("CONFIG_THERMAL_WRITABLE_TRIPS"))
        {
            g.add(&note_row(n));
        }
        page.add(&g);
        fan_groups(ctx, &page, &st);
    }
    if let Ok(st) = json(ctx, &["wifi", "country"]) {
        let g = group(
            &tr!("Wi-Fi Country"),
            Some(&tr!("The country whose radio rules Wi-Fi follows: a two-letter ISO 3166 code such as DE or US.")),
        );
        g.add(&info(
            &tr!("In use"),
            &st["country"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| tr!("Unknown (iw is not installed)")),
        ));
        let entry = adw::EntryRow::builder()
            .title(tr!("Country code"))
            .text(st["configured"].as_str().unwrap_or(""))
            .show_apply_button(true)
            .build();
        g.add(&entry);
        let aic = st["aic8800"].as_bool() == Some(true);
        let follow = adw::SwitchRow::builder()
            .title(tr!("Let the Wi-Fi driver follow it"))
            .subtitle(tr!("The aic8800 driver otherwise uses its own permissive rules. Not yet tried on a board."))
            .active(st["aic8800_follows_country"].as_bool() == Some(true))
            .build();
        if aic {
            g.add(&follow);
        }
        let ctx2 = ctx.clone();
        entry.connect_apply(move |e| {
            let code = e.text().to_uppercase();
            let mut c = Cmd::new(&["wifi", "country"]);
            if aic && follow.is_active() {
                c.args.push("--aic8800-follow-country".into());
            }
            c.names.push(code);
            propose(&ctx2, &tr!("Set the Wi-Fi Country?"), vec![c], false);
        });
        for n in strings(&st["notes"]) {
            if !(aic && n.contains("aic8800")) {
                g.add(&note_row(&n));
            }
        }
        page.add(&g);
    }

    show(&holder, &page);
}

// ---- boot page: U-Boot versions and boot order ---------------------------------

fn media_name(m: &Value) -> String {
    let dev = s(m, "device");
    match s(m, "kind") {
        "spi" => tr!("SPI flash ({device})", device = dev),
        k => tr!("{kind} ({device})", kind = kind_name(k), device = dev),
    }
}

/// Fill `g` with the versions; returns the rows added.
fn version_rows(ctx: &Shared, g: &adw::PreferencesGroup, v: &Value) -> Vec<gtk::Widget> {
    let mut rows: Vec<gtk::Widget> = Vec::new();
    let r = info(
        &tr!("In the U-Boot package"),
        &v["package"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| tr!("no version found")),
    );
    g.add(&r);
    rows.push(r.upcast());
    let starts = v["starts_from"].as_str().unwrap_or("");
    for m in v["media"].as_array().cloned().unwrap_or_default() {
        let state = s(&m, "state");
        let r = row(
            &media_name(&m),
            &m["version"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if state == "none" {
                        tr!("No U-Boot")
                    } else {
                        String::new()
                    }
                }),
        );
        r.set_subtitle_lines(0);
        if s(&m, "device") == starts {
            r.add_suffix(&tag(&tr!("Starts here"), ""));
        }
        // hwtool's state is a fixed English word; only the label is shown.
        let (label, kind) = match state {
            "up to date" => (tr!("Up to date"), "success"),
            "older" => (tr!("Older"), "warning"),
            "newer" => (tr!("Newer"), ""),
            "different" => (tr!("Different"), "warning"),
            "none" => (String::new(), ""),
            _ => (tr!("Needs administrator"), ""),
        };
        if !label.is_empty() {
            r.add_suffix(&tag(&label, kind));
        }
        g.add(&r);
        rows.push(r.upcast());
    }
    let start = v["media"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|m| s(m, "device") == starts);
    if let Some(m) = start {
        if matches!(s(&m, "state"), "older" | "newer" | "different") {
            let (r, b) = action_row(
                &tr!("Update the bootloader"),
                &tr!(
                    "Writes the package's U-Boot to {device}",
                    device = media_name(&m)
                ),
                &tr!("Update"),
                "destructive-action",
            );
            g.add(&r);
            rows.push(r.upcast());
            let target = if s(&m, "kind") == "spi" {
                "spi".to_string()
            } else {
                s(&m, "device").to_string()
            };
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                let c = Cmd::new(&[
                    "boot",
                    "write-bootloader",
                    "--target",
                    &target,
                    "--allow-booted-device",
                ]);
                propose(&ctx2, &tr!("Update the Bootloader?"), vec![c], true);
            });
        }
    }
    rows
}

fn bootloader_groups(ctx: &Shared, page: &adw::PreferencesPage) {
    if let Ok(v) = json(ctx, &["boot", "version"]) {
        let g = group(
            &tr!("Bootloader Version"),
            Some(&tr!(
                "The U-Boot on each boot device, compared with the installed U-Boot package."
            )),
        );
        let rows = Rc::new(RefCell::new(version_rows(ctx, &g, &v)));
        let unreadable = v["media"]
            .as_array()
            .is_some_and(|a| a.iter().any(|m| s(m, "state").starts_with("unreadable")));
        if unreadable {
            let (r, b) = action_row(
                &tr!("Read the boot devices"),
                &tr!("Reading them needs the administrator password"),
                &tr!("Check"),
                "",
            );
            g.add(&r);
            let (ctx2, g2) = (ctx.clone(), g.clone());
            b.connect_clicked(move |_| {
                let (ctx3, g3, rows3, r3) = (ctx2.clone(), g2.clone(), rows.clone(), r.clone());
                privileged_json(&ctx2, &["boot", "version"], move |res| match res {
                    Ok(v) => {
                        for w in rows3.borrow_mut().drain(..) {
                            g3.remove(&w);
                        }
                        g3.remove(&r3);
                        *rows3.borrow_mut() = version_rows(&ctx3, &g3, &v);
                    }
                    Err(e) => alert(&ctx3, &tr!("Cannot Read the Boot Devices"), &e),
                });
            });
        }
        page.add(&g);
    }

    let Ok(o) = json(ctx, &["boot", "order", "show"]) else {
        return;
    };
    let g = group(
        &tr!("Boot Order"),
        Some(&tr!("The order in which U-Boot looks for a system to start. In U-Boot's device tree mmc0 is the SD card; mmc1 is the eMMC.")),
    );
    let default = strings(&o["default"]);
    g.add(&info(&tr!("Built in"), &default.join(", ")));
    match o["writable"].as_str() {
        None => {
            g.add(&note_row(
                &o["reason"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| tr!("Not possible on this board.")),
            ));
        }
        Some(_) => {
            if let Some(saved) = o["saved"].as_array() {
                let saved: Vec<&str> = saved.iter().filter_map(Value::as_str).collect();
                g.add(&info(&tr!("Saved"), &saved.join(", ")));
            }
            let refs: Vec<&str> = default.iter().map(String::as_str).collect();
            let combo = adw::ComboRow::builder()
                .title(tr!("Try first"))
                .model(&gtk::StringList::new(&refs))
                .build();
            g.add(&combo);
            let (r, b) = action_row(
                &tr!("Save the boot order"),
                &tr!("Saved in U-Boot's environment in SPI flash"),
                &tr!("Save"),
                "",
            );
            g.add(&r);
            let ctx2 = ctx.clone();
            let d2 = default.clone();
            b.connect_clicked(move |_| {
                let Some(first) = d2.get(combo.selected() as usize) else {
                    return;
                };
                let mut c = Cmd::new(&["boot", "order", "set"]);
                c.names.push(first.clone());
                c.names.extend(d2.iter().filter(|t| *t != first).cloned());
                propose(&ctx2, &tr!("Change the Boot Order?"), vec![c], false);
            });
            let (r, b) = action_row(
                &tr!("Use the built-in order"),
                &tr!("Erases U-Boot's saved environment"),
                &tr!("Reset"),
                "destructive-action",
            );
            g.add(&r);
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Use the Built-In Boot Order?"),
                    vec![Cmd::new(&["boot", "order", "reset"])],
                    true,
                );
            });
        }
    }
    page.add(&g);
}

/// "bigcore-thermal" -> "Big CPU cores" (zone names of rk3576.dtsi).
fn zone_name(kind: &str) -> String {
    match kind.trim_end_matches("-thermal") {
        "package" => tr!("SoC"),
        "bigcore" => tr!("Big CPU cores"),
        "littlecore" => tr!("Little CPU cores"),
        "gpu" => tr!("GPU"),
        "npu" => tr!("NPU"),
        "ddr" => tr!("Memory"),
        other => other.to_string(),
    }
}

/// The firmware and the device tree of a UEFI image.
fn uefi_group(page: &adw::PreferencesPage, u: &Value) {
    let g = group(
        &tr!("UEFI Firmware"),
        Some(&tr!("This system starts from the board's UEFI firmware and GRUB. The firmware gives the kernel its device tree; overlays, boot options, U-Boot and migration do not apply.")),
    );
    let fw: Vec<&str> = ["firmware_vendor", "firmware_version", "firmware_date"]
        .iter()
        .filter_map(|k| u[*k].as_str())
        .collect();
    g.add(&info(
        &tr!("Firmware"),
        &if fw.is_empty() {
            tr!("Unknown")
        } else {
            fw.join(", ")
        },
    ));
    g.add(&info(
        &tr!("Device tree"),
        &match (s(u, "device_tree"), u["override_file"].as_str()) {
            ("override", Some(f)) => tr!(
                "DTB override from the EFI system partition ({file})",
                file = f
            ),
            ("firmware", _) => tr!("The firmware's own"),
            _ => tr!("Unknown"),
        },
    ));
    if let Some(m) = u["model"].as_str() {
        g.add(&info(&tr!("Model"), m));
    }
    if let Some(soc) = u["soc"].as_str() {
        g.add(&info(&tr!("SoC"), &soc.to_uppercase()));
    }
    page.add(&g);
}

/// The fan: speed now, kernel control with a curve, and a fixed test speed.
fn fan_groups(ctx: &Shared, page: &adw::PreferencesPage, st: &Value) {
    let g = group(&tr!("Fan"), None);
    let running = st["fan"].as_bool() == Some(true);
    g.add(&info(
        &tr!("Speed now"),
        &match st["fan_pwm"].as_u64() {
            Some(p) => format!("{}%", (p * 100 + 127) / 255),
            None if running => tr!("Unknown"),
            None => tr!("No fan driver running"),
        },
    ));
    for n in strings(&st["notes"])
        .iter()
        .filter(|n| !n.contains("CONFIG_THERMAL_WRITABLE_TRIPS"))
    {
        g.add(&note_row(n));
    }
    page.add(&g);

    let sources: Vec<(String, String)> = st["sources"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| Some((v[0].as_str()?.to_string(), v[1].as_str()?.to_string())))
        .collect();
    if !sources.is_empty() {
        let conf = &st["configured"];
        let g = group(
            &tr!("Fan Control"),
            Some(&tr!("The kernel turns the fan up in steps as the SoC gets warmer, and down again 5 °C below each step. Changes take effect after a reboot.")),
        );
        let labels: Vec<String> = sources
            .iter()
            .map(|(n, d)| {
                if n == "fan" {
                    tr!("Fan connector")
                } else {
                    // hwtool's English description, shortened; a
                    // translated one is shown as it is.
                    d.replace(" on header pin ", ", pin ")
                }
            })
            .collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let combo = adw::ComboRow::builder()
            .title(tr!("Fan on"))
            .model(&gtk::StringList::new(&refs))
            .selected(
                conf["pwm"]
                    .as_str()
                    .and_then(|p| sources.iter().position(|(n, _)| n == p))
                    .unwrap_or(0) as u32,
            )
            .build();
        g.add(&combo);
        let curve: Vec<(u32, u32)> = conf["curve"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| Some((p[0].as_u64()? as u32, p[1].as_u64()? as u32)))
                    .collect()
            })
            .filter(|c: &Vec<(u32, u32)>| !c.is_empty())
            .unwrap_or_else(|| vec![(50, 30), (60, 50), (70, 80), (80, 100)]);
        type Point = (adw::ActionRow, gtk::SpinButton, gtk::SpinButton);
        let points: Rc<RefCell<Vec<Point>>> = Rc::new(RefCell::new(Vec::new()));
        let anchor = adw::ActionRow::builder().title(tr!("Add a step")).build();
        let add = gtk::Button::from_icon_name("list-add-symbolic");
        add.set_valign(gtk::Align::Center);
        add.add_css_class("flat");
        add.set_tooltip_text(Some(&tr!("Add a step")));
        anchor.add_suffix(&add);
        anchor.set_activatable_widget(Some(&add));
        let add_point = {
            let (g, points) = (g.clone(), points.clone());
            move |t: u32, d: u32| {
                let r = adw::ActionRow::new();
                let temp = gtk::SpinButton::with_range(30.0, 100.0, 1.0);
                temp.set_value(t as f64);
                temp.set_valign(gtk::Align::Center);
                let duty = gtk::SpinButton::with_range(0.0, 100.0, 5.0);
                duty.set_value(d as f64);
                duty.set_valign(gtk::Align::Center);
                r.add_suffix(&temp);
                r.add_suffix(&gtk::Label::new(Some("°C")));
                r.add_suffix(&duty);
                r.add_suffix(&gtk::Label::new(Some("%")));
                let del = gtk::Button::from_icon_name("list-remove-symbolic");
                del.set_valign(gtk::Align::Center);
                del.add_css_class("flat");
                del.set_tooltip_text(Some(&tr!("Remove this step")));
                r.add_suffix(&del);
                g.add(&r);
                points.borrow_mut().push((r.clone(), temp, duty));
                let (g2, points2) = (g.clone(), points.clone());
                del.connect_clicked(move |_| {
                    let mut v = points2.borrow_mut();
                    if v.len() > 1 {
                        if let Some(i) = v.iter().position(|(x, _, _)| *x == r) {
                            g2.remove(&v.remove(i).0);
                        }
                    }
                });
            }
        };
        for (t, d) in &curve {
            add_point(*t, *d);
        }
        g.add(&anchor);
        {
            let (g, points, anchor) = (g.clone(), points.clone(), anchor.clone());
            add.connect_clicked(move |_| {
                let n = points.borrow().len();
                if n >= 8 {
                    return;
                }
                let (t, d) = points
                    .borrow()
                    .last()
                    .map(|(_, t, d)| (t.value() as u32 + 10, d.value() as u32))
                    .unwrap_or((50, 30));
                g.remove(&anchor);
                add_point(t.min(100), d.min(100));
                g.add(&anchor);
            });
        }
        let (r, b) = action_row(
            &if conf.is_object() {
                tr!("Apply the fan settings")
            } else {
                tr!("Turn on fan control")
            },
            &tr!("Writes a device tree overlay; reboot afterwards"),
            &tr!("Apply"),
            "suggested-action",
        );
        g.add(&r);
        let ctx2 = ctx.clone();
        let points2 = points.clone();
        b.connect_clicked(move |_| {
            let Some((name, _)) = sources.get(combo.selected() as usize) else {
                return;
            };
            let curve: Vec<String> = points2
                .borrow()
                .iter()
                .map(|(_, t, d)| format!("{}:{}", t.value() as u32, d.value() as u32))
                .collect();
            let c = Cmd::new(&["fan", "enable", "--pwm", name, "--curve", &curve.join(",")]);
            propose(&ctx2, &tr!("Turn On Fan Control?"), vec![c], false);
        });
        if conf.is_object() {
            let (r, b) = action_row(
                &tr!("Turn off fan control"),
                &tr!("Removes the overlay; reboot afterwards"),
                &tr!("Turn Off"),
                "destructive-action",
            );
            g.add(&r);
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Turn Off Fan Control?"),
                    vec![Cmd::new(&["fan", "disable"])],
                    true,
                );
            });
        }
        page.add(&g);
    }

    if st["fan_pwm"].is_u64() {
        let g = group(
            &tr!("Test the Fan"),
            Some(&tr!("A fixed speed until the next boot. The temperature no longer changes it until you choose Automatic.")),
        );
        let spin = adw::SpinRow::with_range(0.0, 100.0, 10.0);
        spin.set_title(&tr!("Speed (%)"));
        spin.set_value(100.0);
        g.add(&spin);
        let (r, b) = action_row(&tr!("Run at this speed"), "", &tr!("Set"), "");
        g.add(&r);
        let ctx2 = ctx.clone();
        b.connect_clicked(move |_| {
            let v = format!("{}", spin.value() as u32);
            propose(
                &ctx2,
                &tr!("Run the Fan at a Fixed Speed?"),
                vec![Cmd::new(&["fan", "set", &v])],
                false,
            );
        });
        if st["policy"].as_str() == Some("user_space") {
            let (r, b) = action_row(
                &tr!("Automatic"),
                &tr!("Let the temperature drive the fan again"),
                &tr!("Automatic"),
                "",
            );
            g.add(&r);
            let ctx2 = ctx.clone();
            b.connect_clicked(move |_| {
                propose(
                    &ctx2,
                    &tr!("Let the Temperature Drive the Fan?"),
                    vec![Cmd::new(&["fan", "auto"])],
                    false,
                );
            });
        }
        page.add(&g);
    }
}
