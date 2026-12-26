// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `watch`: run a command periodically and show its output full screen.
//!
//! Modeled after the procps-ng tool of the same name. The command line is run
//! through `cmd.exe` unless `--exec` is given.

use std::env;
use std::ffi::OsString;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::os::windows::process::CommandExt as _;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::builder::OsStringValueParser;
use clap::{Arg, ArgAction, Command};
use uucore::Args;
use uucore::error::{UResult, USimpleError, set_exit_code};
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::Console;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

const MIN_INTERVAL: f64 = 0.1;
const TAB_WIDTH: usize = 8;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// One visible character together with the SGR sequences in effect for it.
#[derive(Clone, Debug, PartialEq)]
struct Cell {
    ch: char,
    style: String,
}

type Screen = Vec<Vec<Cell>>;

struct Options {
    command: Vec<OsString>,
    interval: Duration,
    differences: bool,
    no_title: bool,
    chgexit: bool,
    errexit: bool,
    beep: bool,
    exec: bool,
    color: bool,
}

#[uucore::main(no_signals)]
pub fn uumain<T: Args>(args: T) -> UResult<()> {
    let matches = uucore::clap_localization::handle_clap_result_with_exit_code(uu_app(), args, 1)?;

    let options = Options {
        command: matches
            .get_many::<OsString>("command")
            .expect("command is a required parameter")
            .cloned()
            .collect(),
        interval: *matches
            .get_one::<Duration>("interval")
            .expect("interval has a default"),
        differences: matches.get_flag("differences"),
        no_title: matches.get_flag("no-title"),
        chgexit: matches.get_flag("chgexit"),
        errexit: matches.get_flag("errexit"),
        beep: matches.get_flag("beep"),
        exec: matches.get_flag("exec"),
        color: matches.get_flag("color"),
    };

    watch(&options)
}

pub fn uu_app() -> Command {
    let flag = |id: &'static str, short: char, help: &'static str| {
        Arg::new(id)
            .short(short)
            .long(id)
            .help(help)
            .action(ArgAction::SetTrue)
    };

    Command::new("watch")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Run a command periodically, showing its output full screen")
        .override_usage("watch [OPTIONS] COMMAND...")
        .after_help(
            "The command is run with 'cmd.exe /c'. Use --exec to run a program directly.\n\
             Press Ctrl+C to quit.",
        )
        .args_override_self(true)
        .arg(
            Arg::new("interval")
                .short('n')
                .long("interval")
                .value_name("SECONDS")
                .help("Time between updates, at least 0.1")
                .default_value("2")
                .value_parser(parse_interval),
        )
        .arg(flag(
            "differences",
            'd',
            "Highlight changes between updates",
        ))
        .arg(flag("no-title", 't', "Turn off the header"))
        .arg(flag("chgexit", 'g', "Exit when the output changes"))
        .arg(flag("errexit", 'e', "Exit when the command fails"))
        .arg(flag("beep", 'b', "Beep when the command fails"))
        .arg(flag("exec", 'x', "Run the command without a shell"))
        .arg(flag("color", 'c', "Keep ANSI colors in the output"))
        .arg(
            Arg::new("command")
                .value_name("COMMAND")
                .required(true)
                .num_args(1..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .value_parser(OsStringValueParser::new()),
        )
}

fn parse_interval(value: &str) -> Result<Duration, String> {
    let seconds: f64 = value
        .replace(',', ".")
        .parse()
        .map_err(|_| "not a number".to_string())?;
    Duration::try_from_secs_f64(seconds.max(MIN_INTERVAL))
        .map_err(|_| "out of range".to_string())
        .and_then(|d| {
            if seconds.is_nan() || seconds < 0.0 {
                Err("out of range".to_string())
            } else {
                Ok(d)
            }
        })
}

unsafe extern "system" fn on_ctrl_event(event: u32) -> i32 {
    match event {
        // The first one ends the loop cleanly. If the command ignores it and
        // keeps running, the second one falls through to the default handler.
        Console::CTRL_C_EVENT | Console::CTRL_BREAK_EVENT => {
            i32::from(!INTERRUPTED.swap(true, Ordering::SeqCst))
        }
        _ => 0,
    }
}

/// Switches to the alternate screen buffer for as long as it's alive.
struct AltScreen;

impl AltScreen {
    fn enter() -> Self {
        print!("\x1b[?1049h\x1b[?25l");
        AltScreen
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        print!("\x1b[0m\x1b[?25h\x1b[?1049l");
        _ = io::stdout().flush();
    }
}

fn watch(options: &Options) -> UResult<()> {
    unsafe { Console::SetConsoleCtrlHandler(Some(on_ctrl_event), 1) };

    let interactive = io::stdout().is_terminal();
    let alt_screen = interactive.then(AltScreen::enter);
    let mut previous: Option<Screen> = None;

    loop {
        let started = Instant::now();
        let (output, code) = run_command(options)?;
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Ok(());
        }

        let screen = parse_output(&output, options.color);
        let changed = previous.as_ref().is_some_and(|p| !same_text(p, &screen));
        let highlight = previous.as_ref().filter(|_| options.differences);
        let size = if interactive { terminal_size() } else { None };
        let header = (!options.no_title).then(|| header(options, size.map(|s| s.0)));
        let frame = render(&screen, highlight, header.as_deref(), size);

        let mut out = io::stdout().lock();
        let beep = if options.beep && code != 0 {
            "\x07"
        } else {
            ""
        };
        let clear = if interactive { "\x1b[H\x1b[2J" } else { "" };
        if write!(out, "{clear}{frame}{beep}")
            .and_then(|()| out.flush())
            .is_err()
        {
            return Ok(());
        }

        if (options.errexit && code != 0) || (options.chgexit && changed) {
            // Leave the last frame visible on the main screen.
            if alt_screen.is_some() {
                drop(alt_screen);
                _ = writeln!(out, "{frame}");
            }
            if options.errexit && code != 0 {
                _ = writeln!(io::stderr(), "watch: command exited with status {code}");
                set_exit_code(code);
            }
            return Ok(());
        }
        drop(out);

        previous = Some(screen);

        while started.elapsed() < options.interval {
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Ok(());
            }
            let left = options.interval.saturating_sub(started.elapsed());
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
}

/// Runs the command once and returns its interleaved stdout/stderr and exit code.
fn run_command(options: &Options) -> UResult<(Vec<u8>, i32)> {
    let mut command = if options.exec {
        let mut command = process::Command::new(&options.command[0]);
        command.args(&options.command[1..]);
        command
    } else {
        let shell = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let mut command = process::Command::new(shell);
        // Pass the command line through verbatim: cmd.exe doesn't follow the
        // usual quoting rules. With /s it strips just the outer quotes.
        command
            .raw_arg("/d /s /c \"")
            .raw_arg(options.command.join(" ".as_ref()))
            .raw_arg("\"");
        command
    };

    let failed = |err: io::Error| USimpleError::new(1, format!("failed to run command: {err}"));
    let (mut reader, writer) = io::pipe().map_err(failed)?;
    command
        .stdin(process::Stdio::null())
        .stdout(writer.try_clone().map_err(failed)?)
        .stderr(writer);
    let mut child = command.spawn().map_err(failed)?;
    // `command` holds on to the write ends; we'd never see EOF otherwise.
    drop(command);

    let mut output = Vec::new();
    reader.read_to_end(&mut output).map_err(failed)?;
    let status = child.wait().map_err(failed)?;
    Ok((output, status.code().unwrap_or(1)))
}

/// Turns raw output into lines of cells, expanding tabs and dropping all escape
/// sequences other than (if `color` is set) SGR ones.
fn parse_output(output: &[u8], color: bool) -> Screen {
    let text = String::from_utf8_lossy(output);
    let mut screen = Screen::new();
    let mut line = Vec::new();
    let mut style = String::new();
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\n' => screen.push(std::mem::take(&mut line)),
            // A lone carriage return starts the line over (progress bars).
            '\r' => {
                if !matches!(chars.peek(), Some('\n' | '\r') | None) {
                    line.clear();
                }
            }
            '\t' => loop {
                line.push(Cell {
                    ch: ' ',
                    style: style.clone(),
                });
                if line.len() % TAB_WIDTH == 0 {
                    break;
                }
            },
            '\x1b' => match chars.next() {
                // CSI: parameters followed by a final byte in '@'..='~'.
                Some('[') => {
                    let mut params = String::new();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            if c == 'm' && color {
                                if params.is_empty() || params == "0" {
                                    style.clear();
                                } else {
                                    style.push_str("\x1b[");
                                    style.push_str(&params);
                                    style.push('m');
                                }
                            }
                            break;
                        }
                        params.push(c);
                    }
                }
                // OSC (hyperlinks, titles): ends with BEL or ESC '\'.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            c if c.is_control() => {}
            c => line.push(Cell {
                ch: c,
                style: style.clone(),
            }),
        }
    }

    if !line.is_empty() {
        screen.push(line);
    }
    screen
}

fn same_text(a: &Screen, b: &Screen) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.iter().map(|c| c.ch).eq(b.iter().map(|c| c.ch)))
}

fn char_width(ch: char) -> usize {
    textwrap::core::display_width(ch.encode_utf8(&mut [0; 4]))
}

/// Builds the text of one frame, clipped to `size` (columns, rows) if given.
fn render(
    screen: &Screen,
    previous: Option<&Screen>,
    header: Option<&str>,
    size: Option<(usize, usize)>,
) -> String {
    let (columns, mut rows) = size.unwrap_or((usize::MAX, usize::MAX));
    let mut lines = Vec::new();

    if let Some(header) = header {
        lines.push(header.to_string());
        lines.push(String::new());
        rows = rows.saturating_sub(2);
    }

    for (y, line) in screen.iter().take(rows).enumerate() {
        let old = previous.map(|p| p.get(y).map_or(&[][..], Vec::as_slice));
        let mut out = String::new();
        let mut current = String::new();
        let mut width = 0;

        for (x, cell) in line.iter().enumerate() {
            width += char_width(cell.ch);
            if width > columns {
                break;
            }
            let changed = old.is_some_and(|old| old.get(x).map(|c| c.ch) != Some(cell.ch));
            let mut style = cell.style.clone();
            if changed {
                style.push_str("\x1b[7m");
            }
            if style != current {
                if !current.is_empty() {
                    out.push_str("\x1b[0m");
                }
                out.push_str(&style);
                current = style;
            }
            out.push(cell.ch);
        }
        if !current.is_empty() {
            out.push_str("\x1b[0m");
        }
        lines.push(out);
    }

    lines.truncate(size.map_or(usize::MAX, |s| s.1));
    let mut frame = lines.join("\n");
    // Without a known height, frames are written one after another.
    if size.is_none() {
        frame.push('\n');
    }
    frame
}

/// "Every 2.0s: command" on the left, host name and time on the right.
fn header(options: &Options, columns: Option<usize>) -> String {
    let command = options.command.join(" ".as_ref());
    let left = format!(
        "Every {:.1}s: {}",
        options.interval.as_secs_f64(),
        command.to_string_lossy().replace(char::is_control, " ")
    );

    let mut t = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut t) };
    let right = format!(
        "{}: {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        env::var("COMPUTERNAME").unwrap_or_default(),
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond
    );

    layout_header(&left, &right, columns)
}

fn layout_header(left: &str, right: &str, columns: Option<usize>) -> String {
    let Some(columns) = columns else {
        return format!("{left}  {right}");
    };
    let room = columns.saturating_sub(textwrap::core::display_width(right) + 1);
    let mut width = 0;
    let left: String = left
        .chars()
        .take_while(|&c| {
            width += char_width(c);
            width <= room
        })
        .collect();
    let pad = columns.saturating_sub(textwrap::core::display_width(&left));
    let line = format!("{left}{right:>pad$}");
    line.chars().take(columns).collect()
}

fn terminal_size() -> Option<(usize, usize)> {
    let mut info = Console::CONSOLE_SCREEN_BUFFER_INFO::default();
    let ok = unsafe {
        let stdout = Console::GetStdHandle(Console::STD_OUTPUT_HANDLE);
        Console::GetConsoleScreenBufferInfo(stdout, &mut info)
    };
    let window = info.srWindow;
    (ok != 0).then(|| {
        (
            (window.Right - window.Left + 1).max(1) as usize,
            (window.Bottom - window.Top + 1).max(1) as usize,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(screen: &Screen) -> Vec<String> {
        screen
            .iter()
            .map(|l| l.iter().map(|c| c.ch).collect())
            .collect()
    }

    #[test]
    fn command_keeps_its_own_options() {
        let m = uu_app()
            .try_get_matches_from(["watch", "-n", "1", "-d", "ls", "-n", "-t"])
            .unwrap();
        let command: Vec<_> = m.get_many::<OsString>("command").unwrap().collect();
        assert_eq!(command, ["ls", "-n", "-t"]);
        assert!(m.get_flag("differences"));
        assert!(!m.get_flag("no-title"));
    }

    #[test]
    fn interval() {
        assert_eq!(parse_interval("1,5"), Ok(Duration::from_millis(1500)));
        assert_eq!(parse_interval("0"), Ok(Duration::from_millis(100)));
        assert!(parse_interval("-1").is_err());
        assert!(parse_interval("nan").is_err());
        assert!(parse_interval("inf").is_err());
        assert!(parse_interval("x").is_err());
    }

    #[test]
    fn parsing() {
        let screen = parse_output(b"a\tb\r\n10%\r100%\n\x1b]8;;u\x1b\\link\x1b]8;;\x07", false);
        assert_eq!(text(&screen), ["a       b", "100%", "link"]);
    }

    #[test]
    fn colors_only_when_asked() {
        let input = b"\x1b[31mr\x1b[0mn";
        let plain = parse_output(input, false);
        assert_eq!(render(&plain, None, None, None), "rn\n");
        let color = parse_output(input, true);
        assert_eq!(render(&color, None, None, None), "\x1b[31mr\x1b[0mn\n");
    }

    #[test]
    fn differences_are_highlighted() {
        let old = parse_output(b"ab\n", false);
        let new = parse_output(b"ac\n", false);
        assert!(!same_text(&old, &new));
        assert_eq!(render(&new, Some(&old), None, None), "a\x1b[7mc\x1b[0m\n");
    }

    #[test]
    fn clipping() {
        let screen = parse_output(b"abcdef\n2\n3\n", false);
        assert_eq!(render(&screen, None, None, Some((3, 2))), "abc\n2");
        assert_eq!(render(&screen, None, Some("h"), Some((3, 1))), "h");
        assert_eq!(layout_header("Every: long", "now", Some(10)), "Every: now");
    }
}
