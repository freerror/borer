mod core;
mod tui;

use anyhow::Result;
use core::{config::Config, manager::Manager};
use ratatui::crossterm::{event::{self, DisableMouseCapture, EnableMouseCapture, Event}, execute};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tui::app::App;

fn main() -> Result<()> {
    // ssh re-invokes us as its SSH_ASKPASS helper: answer from the running borer and exit.
    if let Ok(sock) = std::env::var(core::askpass::ENV_SOCK) {
        std::process::exit(core::askpass::run_helper(&sock));
    }
    let path = match std::env::var_os("BORER_CONFIG") {
        Some(p) => p.into(),
        None => Config::default_path()?,
    };
    let config = Config::load(&path)?;
    let rt = tokio::runtime::Runtime::new()?;
    let bin = std::env::var("BORER_SSH").unwrap_or_else(|_| "ssh".into());
    let (mut manager, events) = Manager::new(rt.handle().clone(), bin);
    manager.set_settings(config.settings.clone());
    let askpass = std::env::current_exe().and_then(|exe| manager.enable_askpass(exe));
    let mut app = App::new(config, path, manager, events);
    if let Err(e) = askpass {
        app.status = format!("Password prompts unavailable (key/agent auth only): {e}");
    }
    app.autostart();

    // SIGTERM/SIGHUP (e.g. closed terminal) must still stop the ssh children.
    let term = Arc::new(AtomicBool::new(false));
    {
        let term = term.clone();
        rt.spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut a), Ok(mut b), Ok(mut c)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::hangup()),
                signal(SignalKind::interrupt()),
            ) else {
                return;
            };
            tokio::select! { _ = a.recv() => {}, _ = b.recv() => {}, _ = c.recv() => {} }
            term.store(true, Ordering::Relaxed);
        });
    }

    let mut terminal = ratatui::init(); // also installs a panic hook that restores the terminal
    let result = run(&mut terminal, &mut app, &term);
    let mouse_cleanup = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    app.shutdown(); // stop ssh children before the runtime goes away
    result?;
    Ok(mouse_cleanup?)
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App, term: &AtomicBool) -> Result<()> {
    execute!(std::io::stdout(), EnableMouseCapture)?;
    while !app.quit && !term.load(Ordering::Relaxed) {
        app.poll_events();
        let area = terminal.draw(|f| tui::ui::draw(f, app))?.area;
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) => app.on_key(key),
                Event::Mouse(mouse) => tui::ui::on_mouse(app, area, mouse),
                _ => {}
            }
        }
    }
    Ok(())
}
