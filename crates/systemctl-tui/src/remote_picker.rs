use std::{
  collections::HashSet,
  fs,
  io::{self, Write},
  path::PathBuf,
};

use anyhow::{Context, Result};
use crossterm::{
  cursor,
  event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
  queue,
  style::{Attribute, Print, SetAttribute},
  terminal::{self, ClearType},
};
use dialoguer::Input;

const MANUAL_ENTRY: &str = "Enter a host manually…";
const PROMPT: &str = "Remote host";

/// Prompt for a remote host before the main TUI starts. Returns `None` if the user cancels.
pub fn choose_remote_host() -> Result<Option<String>> {
  let mut hosts = ssh_config_hosts();
  deduplicate(&mut hosts);

  let mut choices = hosts.clone();
  choices.push(MANUAL_ENTRY.to_string());

  let selection = select(&choices).context("Failed to read remote host selection")?;

  let Some(selection) = selection else {
    return Ok(None);
  };

  let host = if selection == hosts.len() {
    Input::<String>::new()
      .with_prompt("SSH host")
      .validate_with(|value: &String| -> std::result::Result<(), &str> {
        if value.trim().is_empty() {
          Err("host cannot be empty")
        } else {
          Ok(())
        }
      })
      .interact_text()
      .context("Failed to read remote host")?
      .trim()
      .to_string()
  } else {
    hosts[selection].clone()
  };

  Ok(Some(host))
}

/// What a keypress did to the picker
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
  Continue,
  Selected(usize),
  Cancelled,
}

/// Selection state for the host list, kept apart from the terminal so it can be tested
struct Picker {
  len: usize,
  selected: usize,
  /// Index of the first visible item when the list is taller than the terminal
  offset: usize,
}

impl Picker {
  fn new(len: usize) -> Self {
    Self { len, selected: 0, offset: 0 }
  }

  fn handle_key(&mut self, key: KeyEvent, page_size: usize) -> Outcome {
    if key.kind == KeyEventKind::Release {
      return Outcome::Continue;
    }
    let page_size = page_size.max(1);
    let last = self.len.saturating_sub(1);
    match key.code {
      KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Outcome::Cancelled,
      KeyCode::Esc | KeyCode::Char('q') => return Outcome::Cancelled,
      KeyCode::Enter | KeyCode::Char(' ') => return Outcome::Selected(self.selected),
      // Up and down wrap around, like dialoguer's Select did
      KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
        self.selected = if self.selected == 0 { last } else { self.selected - 1 };
      },
      KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
        self.selected = if self.selected >= last { 0 } else { self.selected + 1 };
      },
      KeyCode::PageUp | KeyCode::Left | KeyCode::Char('h') => self.selected = self.selected.saturating_sub(page_size),
      KeyCode::PageDown | KeyCode::Right | KeyCode::Char('l') => self.selected = (self.selected + page_size).min(last),
      KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
      KeyCode::End | KeyCode::Char('G') => self.selected = last,
      _ => {},
    }
    self.scroll_to_selection(page_size);
    Outcome::Continue
  }

  fn scroll_to_selection(&mut self, page_size: usize) {
    if self.selected < self.offset {
      self.offset = self.selected;
    } else if self.selected >= self.offset + page_size {
      self.offset = self.selected + 1 - page_size;
    }
  }
}

/// Let the user pick one of `items` with the keyboard. Returns `None` if they cancel.
///
/// We used to use dialoguer's `Select` for this, but it reads keys via the `console` crate,
/// which doesn't understand the `ESC O A` form of arrow keys that terminals send in
/// "application cursor" mode (Windows Terminal/WSL, sometimes zsh). crossterm handles both.
fn select(items: &[String]) -> io::Result<Option<usize>> {
  let mut stderr = io::stderr();
  let mut picker = Picker::new(items.len());
  // Leave a row for the prompt and one spare so the list doesn't scroll the prompt away
  let page_size = || terminal::size().map(|(_, rows)| (rows as usize).saturating_sub(2).max(1)).unwrap_or(10);

  terminal::enable_raw_mode()?;
  queue!(stderr, cursor::Hide)?;
  let result = (|| {
    let mut drawn_lines = 0;
    loop {
      let page = page_size();
      picker.scroll_to_selection(page);
      drawn_lines = draw(&mut stderr, items, &picker, page, drawn_lines)?;
      if let Event::Key(key) = event::read()? {
        match picker.handle_key(key, page) {
          Outcome::Continue => {},
          outcome => {
            clear_lines(&mut stderr, drawn_lines)?;
            return Ok(match outcome {
              Outcome::Selected(index) => Some(index),
              _ => None,
            });
          },
        }
      }
    }
  })();
  // Restore the terminal even if reading or drawing failed
  let _ = queue!(stderr, cursor::Show);
  let _ = stderr.flush();
  let _ = terminal::disable_raw_mode();

  if let Ok(Some(index)) = result {
    eprintln!("{PROMPT}: {}", items[index]);
  }
  result
}

/// Draw the prompt and the visible part of the list over the previous `drawn_lines`.
/// Returns how many lines were drawn.
///
/// Lines are overwritten in place rather than clearing the screen first: clearing from the
/// top-left corner makes some terminals (tmux's `scroll-on-clear`) push the old list into
/// scrollback on every keypress.
fn draw(out: &mut impl Write, items: &[String], picker: &Picker, page: usize, drawn_lines: usize) -> io::Result<usize> {
  move_up(out, drawn_lines)?;
  queue!(out, Print(format!("{PROMPT}:")), terminal::Clear(ClearType::UntilNewLine), Print("\r\n"))?;
  let visible = items.iter().enumerate().skip(picker.offset).take(page);
  let mut lines = 1;
  for (index, item) in visible {
    if index == picker.selected {
      queue!(out, SetAttribute(Attribute::Bold), Print(format!("> {item}")), SetAttribute(Attribute::Reset))?;
    } else {
      queue!(out, Print(format!("  {item}")))?;
    }
    queue!(out, terminal::Clear(ClearType::UntilNewLine), Print("\r\n"))?;
    lines += 1;
  }
  // The list can get shorter if the terminal grew; wipe whatever's left of the old one
  queue!(out, terminal::Clear(ClearType::FromCursorDown))?;
  out.flush()?;
  Ok(lines)
}

/// Blank out the `lines` lines we printed and leave the cursor where they started
fn clear_lines(out: &mut impl Write, lines: usize) -> io::Result<()> {
  move_up(out, lines)?;
  for _ in 0..lines {
    queue!(out, terminal::Clear(ClearType::CurrentLine), Print("\r\n"))?;
  }
  move_up(out, lines)?;
  out.flush()
}

fn move_up(out: &mut impl Write, lines: usize) -> io::Result<()> {
  if lines > 0 {
    queue!(out, cursor::MoveUp(lines as u16))?;
  }
  queue!(out, cursor::MoveToColumn(0))
}

fn ssh_config_hosts() -> Vec<String> {
  let Some(home) = std::env::var_os("HOME") else {
    return vec![];
  };
  let config_path = PathBuf::from(home).join(".ssh/config");
  fs::read_to_string(config_path).map(|contents| parse_ssh_config_hosts(&contents)).unwrap_or_default()
}

fn parse_ssh_config_hosts(config: &str) -> Vec<String> {
  config
    .lines()
    .filter_map(|line| {
      let line = line.split('#').next()?.trim();
      let (keyword, value) = line.split_once(char::is_whitespace)?;
      if !keyword.eq_ignore_ascii_case("host") {
        return None;
      }
      Some(
        value.split_whitespace().filter(|host| !host.contains(['*', '?', '!'])).map(str::to_string).collect::<Vec<_>>(),
      )
    })
    .flatten()
    .collect()
}

fn deduplicate(hosts: &mut Vec<String>) {
  let mut seen = HashSet::new();
  hosts.retain(|host| seen.insert(host.clone()));
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_literal_ssh_host_aliases() {
    let config = r#"
Host prod web
  HostName prod.example.com

host *.internal !bastion
  User deploy

HOST staging # a comment
  HostName staging.example.com
"#;

    assert_eq!(parse_ssh_config_hosts(config), ["prod", "web", "staging"]);
  }

  fn press(picker: &mut Picker, code: KeyCode) -> Outcome {
    picker.handle_key(KeyEvent::new(code, KeyModifiers::NONE), 3)
  }

  #[test]
  fn arrows_move_and_wrap_around() {
    let mut picker = Picker::new(4);
    press(&mut picker, KeyCode::Down);
    assert_eq!(picker.selected, 1);
    press(&mut picker, KeyCode::Up);
    press(&mut picker, KeyCode::Up);
    assert_eq!(picker.selected, 3);
    press(&mut picker, KeyCode::Down);
    assert_eq!(picker.selected, 0);
  }

  #[test]
  fn page_keys_jump_by_a_page_without_wrapping() {
    let mut picker = Picker::new(10);
    press(&mut picker, KeyCode::PageDown);
    assert_eq!(picker.selected, 3);
    for _ in 0..5 {
      press(&mut picker, KeyCode::PageDown);
    }
    assert_eq!(picker.selected, 9);
    press(&mut picker, KeyCode::PageUp);
    assert_eq!(picker.selected, 6);
    press(&mut picker, KeyCode::Home);
    assert_eq!(picker.selected, 0);
    press(&mut picker, KeyCode::End);
    assert_eq!(picker.selected, 9);
  }

  #[test]
  fn scrolls_to_keep_the_selection_visible() {
    let mut picker = Picker::new(10);
    for _ in 0..4 {
      press(&mut picker, KeyCode::Down);
    }
    // page size 3: items 2..=4 visible
    assert_eq!((picker.selected, picker.offset), (4, 2));
    press(&mut picker, KeyCode::Home);
    assert_eq!(picker.offset, 0);
  }

  #[test]
  fn enter_selects_and_escape_cancels() {
    let mut picker = Picker::new(3);
    press(&mut picker, KeyCode::Char('j'));
    assert_eq!(press(&mut picker, KeyCode::Enter), Outcome::Selected(1));
    assert_eq!(press(&mut picker, KeyCode::Esc), Outcome::Cancelled);
    assert_eq!(picker.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 3), Outcome::Cancelled);
  }

  #[test]
  fn deduplicates_hosts_without_reordering_them() {
    let mut hosts = vec!["recent".into(), "prod".into(), "recent".into(), "staging".into()];
    deduplicate(&mut hosts);
    assert_eq!(hosts, ["recent", "prod", "staging"]);
  }
}
