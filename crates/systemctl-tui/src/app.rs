use std::{
  process::{Command, ExitStatus},
  sync::Arc,
};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, Mutex};
use tracing::debug;

use crate::{
  action::Action,
  components::{
    home::{Home, LogOrder, Mode, UnitStatus},
    Component,
  },
  event::EventHandler,
  systemd::{get_all_services, running_as_root, Scope, UnitId, UnitScope},
  terminal::TerminalHandler,
};

pub struct App {
  pub scope: Scope,
  pub home: Arc<Mutex<Home>>,
  pub limit_units: Vec<String>,
  pub should_quit: bool,
}

impl App {
  pub fn new(
    scope: Scope,
    limit_units: Vec<String>,
    log_order: LogOrder,
    status_filter: &[UnitStatus],
  ) -> Result<Self> {
    let home = Home::new(scope, &limit_units, log_order).with_status_filter(status_filter);
    let home = Arc::new(Mutex::new(home));
    Ok(Self { scope, home, limit_units, should_quit: false })
  }

  pub async fn run(&mut self) -> Result<()> {
    let (action_tx, mut action_rx) = mpsc::unbounded_channel();

    let (debounce_tx, mut debounce_rx) = mpsc::unbounded_channel();

    let cloned_action_tx = action_tx.clone();
    tokio::spawn(async move {
      let debounce_duration = std::time::Duration::from_millis(0);
      let debouncing = Arc::new(Mutex::new(false));

      loop {
        let _ = debounce_rx.recv().await;

        if *debouncing.lock().await {
          continue;
        }

        *debouncing.lock().await = true;

        let action_tx = cloned_action_tx.clone();
        let debouncing = debouncing.clone();
        tokio::spawn(async move {
          tokio::time::sleep(debounce_duration).await;
          let _ = action_tx.send(Action::Render);
          *debouncing.lock().await = false;
        });
      }
    });

    self.home.lock().await.init(action_tx.clone())?;

    let units = get_all_services(self.scope, &self.limit_units).await.with_context(|| {
      // "run with sudo" is only sensible advice for the local failure mode; on a remote
      // host the usual cause is that systemd isn't actually running there (e.g. a distro
      // that merely has the systemd package installed)
      match crate::ssh::remote_host() {
        Some(ssh_host) => format!("Unable to get services from {}. Is systemd running on it?", ssh_host.host),
        None => "Unable to get services. Check that systemd is running and try running this tool with sudo.".into(),
      }
    })?;
    self.home.lock().await.set_units(units.units);

    // Fetch unit files (includes enablement state and disabled units not returned by ListUnits)
    action_tx.send(Action::RefreshUnitFiles)?;

    let terminal = TerminalHandler::new(self.home.clone());
    let mut event = EventHandler::new(self.home.clone(), action_tx.clone());

    terminal.render().await;

    loop {
      if let Some(action) = action_rx.recv().await {
        match &action {
          // these are too big to log in full
          Action::SetLogs { .. } => debug!("action: SetLogs"),
          Action::SetServices { .. } => debug!("action: SetServices"),
          _ => debug!("action: {:?}", action),
        }

        match action {
          Action::Render => terminal.render().await,
          Action::DebouncedRender => debounce_tx.send(Action::Render).unwrap(),
          Action::Noop => {},
          Action::Quit => self.should_quit = true,
          Action::Resize(_, _) => terminal.render().await,
          // These would normally be in home.rs, but they need to do some terminal and event handling stuff that's easier here
          Action::EditUnit { unit, full } => {
            if crate::ssh::remote_host().is_some() {
              action_tx.send(Action::EnterError(
                "Editing unit files on a remote host isn't supported yet. Press v to view the unit file instead."
                  .into(),
              ))?;
              continue;
            }

            // `systemctl edit` writes the override somewhere systemd won't clobber on package
            // updates (unlike editing a vendor file in /usr/lib directly), and runs daemon-reload
            // itself if anything changed
            let verb: &[&str] = if full { &["edit", "--full"] } else { &["edit"] };
            let cmd = systemctl_command(&unit, verb);
            match run_in_terminal(self.home.clone(), &terminal, &mut event, &action_tx, cmd, failure_hint(&unit))
              .await?
            {
              Ok(status) if status.success() => {
                action_tx.send(Action::RefreshUnitRuntimeInfo(unit))?;
                action_tx.send(Action::RefreshServices)?;
                action_tx.send(Action::RefreshUnitFiles)?;
                action_tx.send(Action::EnterMode(Mode::ServiceList))?;
              },
              // run_in_terminal already paused so the user could read systemctl's own error
              Ok(_) => action_tx.send(Action::EnterMode(Mode::ServiceList))?,
              Err(e) => action_tx.send(Action::EnterError(format!("Failed to run `systemctl edit`: {e}")))?,
            }
          },
          Action::ViewUnit(unit) => {
            if let Some(ssh_host) = crate::ssh::remote_host() {
              // Can't hand the remote pager our terminal easily, so fetch the text and page it locally
              let args = systemctl_args(&unit, &["cat"]);
              let args = args.iter().map(String::as_str).collect::<Vec<_>>();
              match ssh_host.command("systemctl", &args).output() {
                Ok(output) if output.status.success() => {
                  let contents = String::from_utf8_lossy(&output.stdout).into_owned();
                  // Name the temp file after the unit so the pager prompt shows e.g. "docker.service"
                  show_in_pager(self.home.clone(), &terminal, &mut event, &action_tx, &unit.name, &contents).await?;
                },
                Ok(output) => {
                  let stderr = String::from_utf8_lossy(&output.stderr);
                  action_tx.send(Action::EnterError(format!(
                    "Failed to read unit file for `{}`: {}",
                    unit.name,
                    stderr.trim()
                  )))?;
                },
                Err(e) => {
                  action_tx.send(Action::EnterError(format!("Failed to read unit file for `{}`: {e}", unit.name)))?;
                },
              }
              continue;
            }

            // Let systemctl page its own output so we get its syntax highlighting
            let mut cmd = systemctl_command(&unit, &["cat"]);
            // systemd's default less flags include F (quit if the output fits on one screen), which
            // would flash the unit file and drop straight back into the TUI
            if std::env::var_os("SYSTEMD_LESS").is_none() {
              cmd.env("SYSTEMD_LESS", "RSMK");
            }
            match run_in_terminal(self.home.clone(), &terminal, &mut event, &action_tx, cmd, None).await? {
              Ok(_) => action_tx.send(Action::EnterMode(Mode::ServiceList))?,
              Err(e) => action_tx.send(Action::EnterError(format!("Failed to run `systemctl cat`: {e}")))?,
            }
          },
          Action::OpenLogsInPager { logs } => {
            show_in_pager(
              self.home.clone(),
              &terminal,
              &mut event,
              &action_tx,
              "systemctl-tui-logs.txt",
              &logs.join("\n"),
            )
            .await?;
          },
          _ => {
            if let Some(_action) = self.home.lock().await.dispatch(action) {
              action_tx.send(_action)?
            };
          },
        }
      }
      if self.should_quit {
        terminal.stop()?;
        event.stop();
        terminal.task.await?;
        event.task.await?;
        break;
      }
    }
    Ok(())
  }
}

/// `systemctl` arguments for running `verb` against `unit`, in the unit's scope
fn systemctl_args(unit: &UnitId, verb: &[&str]) -> Vec<String> {
  let mut args = vec![];
  if unit.scope == UnitScope::User {
    args.push("--user".to_string());
  }
  args.extend(verb.iter().map(|s| s.to_string()));
  args.push(unit.name.clone());
  args
}

fn systemctl_command(unit: &UnitId, verb: &[&str]) -> Command {
  let mut cmd = Command::new("systemctl");
  cmd.args(systemctl_args(unit, verb));
  cmd
}

/// Extra advice to show if `systemctl edit` fails, when we can guess at the cause
fn failure_hint(unit: &UnitId) -> Option<String> {
  (unit.scope == UnitScope::Global && !running_as_root()).then(|| {
    format!(
      "Editing system units usually needs root. Try `sudo systemctl edit {}`, or run systemctl-tui with sudo.",
      unit.name
    )
  })
}

/// Drop out of the TUI and run an interactive command (an editor, a pager) in the terminal,
/// then restore the TUI. Replaces `event` with a fresh handler (the old one is stopped).
///
/// If the command fails, wait for Enter before restoring the TUI: whatever the command printed
/// about why it failed would otherwise vanish behind the TUI immediately. We can't capture its
/// stderr instead because `systemctl edit` refuses to run unless stderr is a TTY.
async fn run_in_terminal(
  home: Arc<Mutex<Home>>,
  terminal: &TerminalHandler,
  event: &mut EventHandler,
  action_tx: &mpsc::UnboundedSender<Action>,
  mut cmd: Command,
  failure_hint: Option<String>,
) -> Result<std::io::Result<ExitStatus>> {
  event.stop();
  let mut tui = terminal.tui.lock().await;
  tui.exit()?;

  let status = cmd.status();
  if let Ok(status) = &status {
    if !status.success() {
      if let Some(hint) = failure_hint {
        eprintln!("\n{hint}");
      }
      eprint!("\nPress Enter to return to systemctl-tui...");
      let _ = std::io::stdin().read_line(&mut String::new());
    }
  }

  tui.enter()?;
  tui.clear()?;
  *event = EventHandler::new(home, action_tx.clone());
  Ok(status)
}

/// Drop out of the TUI, show `contents` in the user's pager via a temp file named `file_name`,
/// then restore the TUI. Replaces `event` with a fresh handler (the old one is stopped).
async fn show_in_pager(
  home: Arc<Mutex<Home>>,
  terminal: &TerminalHandler,
  event: &mut EventHandler,
  action_tx: &mpsc::UnboundedSender<Action>,
  file_name: &str,
  contents: &str,
) -> Result<()> {
  event.stop();
  let mut tui = terminal.tui.lock().await;
  tui.exit()?;

  let temp_path = std::env::temp_dir().join(file_name);
  if let Err(e) = std::fs::write(&temp_path, contents) {
    tui.enter()?;
    tui.clear()?;
    *event = EventHandler::new(home, action_tx.clone());
    action_tx.send(Action::EnterError(format!("Failed to write temp file: {e}")))?;
  } else {
    let pager = std::env::var("PAGER").unwrap_or_else(|_| "less".to_string());
    match Command::new(&pager).arg(&temp_path).status() {
      Ok(_) => {
        tui.enter()?;
        tui.clear()?;
        *event = EventHandler::new(home, action_tx.clone());
        action_tx.send(Action::EnterMode(Mode::ServiceList))?;
      },
      Err(e) => {
        tui.enter()?;
        tui.clear()?;
        *event = EventHandler::new(home, action_tx.clone());
        action_tx.send(Action::EnterError(format!("Failed to open pager `{pager}`: {e}")))?;
      },
    }
    let _ = std::fs::remove_file(&temp_path);
  }
  Ok(())
}
