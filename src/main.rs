mod core;
mod tui;

use anyhow::Result;
use core::{config::Config, manager::Manager};
use ratatui::crossterm::event::{self, Event};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tui::app::App;

fn main() -> Result<()> {
    // ssh re-invokes us as its SSH_ASKPASS helper: answer from the running bore and exit.
    if let Ok(sock) = std::env::var(core::askpass::ENV_SOCK) {
        std::process::exit(core::askpass::run_helper(&sock));
    }
    let path = match std::env::var_os("BORE_CONFIG") {
        Some(p) => p.into(),
        None => Config::default_path()?,
    };
    let config = Config::load(&path)?;
    let rt = tokio::runtime::Runtime::new()?;
    let bin = std::env::var("BORE_SSH").unwrap_or_else(|_| "ssh".into());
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
    ratatui::restore();
    app.shutdown(); // stop ssh children before the runtime goes away
    result
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App, term: &AtomicBool) -> Result<()> {
    while !app.quit && !term.load(Ordering::Relaxed) {
        terminal.draw(|f| tui::ui::draw(f, app))?;
        app.poll_events();
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()? {
                app.on_key(key);
            }
    }
    Ok(())
}
