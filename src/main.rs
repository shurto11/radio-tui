use std::collections::HashMap;
use std::io::{self, stdout};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use chrono::{Local, Timelike};
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use quick_xml::events::Event as XmlEvent;
use quick_xml::reader::Reader;
use ratatui::{prelude::*, widgets::*};

// ─── 定数定義 ────────────────────────────────────────────────────────────────

struct Device {
    name: &'static str,
    sample_rate: u32,
    sink_cmd: &'static str,
}

struct Station {
    name: &'static str,
    freq_hz: u64,
}

/// 番組表の取得元
#[derive(Copy, Clone)]
enum DataSource {
    Unavailable,           // FM Haro! など取得不可
    Radiko(&'static str), // radiko station ID
    NhkFm,                // NHK API v3 papiPgDateRadio
}

const DEVICES: &[Device] = &[
    Device {
        name: "PC (aplay)",
        sample_rate: 32000,
        sink_cmd: "aplay -D plughw:0,0 -r 32000 -f S16_LE -t raw -c 1",
    },
    Device {
        name: "Bluetooth (A2DP)",
        sample_rate: 44100,
        sink_cmd: "pacat --format=s16le --rate=44100 --channels=1 --device=bluez_sink.04_21_44_09_9B_7E.a2dp_sink",
    },
];

const STATIONS: &[Station] = &[
    Station { name: "FM Haro!   76.1 MHz", freq_hz: 76_100_000 },
    Station { name: "K-MIX      78.4 MHz", freq_hz: 78_400_000 },
    Station { name: "NHK-FM     82.1 MHz", freq_hz: 82_100_000 },
    Station { name: "SBSラジオ  94.7 MHz", freq_hz: 94_700_000 },
];

const DATA_SOURCES: &[DataSource] = &[
    DataSource::Unavailable,
    DataSource::Radiko("K-MIX"),
    DataSource::NhkFm,
    DataSource::Radiko("SBS"),
];

// ─── 番組データ ───────────────────────────────────────────────────────────────

#[derive(Clone)]
struct ProgramInfo {
    start: String,
    end: String,
    start_min: u32,
    title: String,
}

#[derive(Clone)]
enum ProgramData {
    Unavailable,
    Loading,
    Ready(Vec<ProgramInfo>),
    FetchError(String),
}

// ─── radiko 取得・解析 ────────────────────────────────────────────────────────

fn parse_radiko_time(s: &str) -> (String, u32) {
    if s.len() >= 12 {
        let h: u32 = s[8..10].parse().unwrap_or(0);
        let m: u32 = s[10..12].parse().unwrap_or(0);
        (format!("{:02}:{:02}", h, m), h * 60 + m)
    } else {
        ("??:??".to_string(), 0)
    }
}

fn parse_radiko_xml(xml: &str, target_ids: &[&str]) -> HashMap<String, Vec<ProgramInfo>> {
    let mut result: HashMap<String, Vec<ProgramInfo>> = HashMap::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut cur_station: Option<String> = None;
    let mut prog_start: Option<(String, u32)> = None;
    let mut prog_end: Option<(String, u32)> = None;
    let mut in_title = false;

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => match e.name().as_ref() {
                b"station" => {
                    let id = e
                        .attributes()
                        .filter_map(|a| a.ok())
                        .find(|a| a.key.as_ref() == b"id")
                        .and_then(|a| String::from_utf8(a.value.into_owned()).ok());
                    cur_station = id.filter(|id| target_ids.contains(&id.as_str()));
                    prog_start = None;
                    prog_end = None;
                }
                b"prog" if cur_station.is_some() => {
                    prog_start = None;
                    prog_end = None;
                    for attr in e.attributes().filter_map(|a| a.ok()) {
                        let val = String::from_utf8_lossy(attr.value.as_ref()).into_owned();
                        match attr.key.as_ref() {
                            b"ft" => prog_start = Some(parse_radiko_time(&val)),
                            b"to" => prog_end = Some(parse_radiko_time(&val)),
                            _ => {}
                        }
                    }
                    in_title = false;
                }
                b"title" if cur_station.is_some() && prog_start.is_some() => {
                    in_title = true;
                }
                _ => {}
            },

            Ok(XmlEvent::Text(e)) if in_title => {
                if let (Some(station), Some((s_str, s_min)), Some((e_str, _))) =
                    (&cur_station, &prog_start, &prog_end)
                {
                    let title = e.unescape().unwrap_or_default().trim().to_string();
                    if !title.is_empty() {
                        result.entry(station.clone()).or_default().push(ProgramInfo {
                            start: s_str.clone(),
                            end: e_str.clone(),
                            start_min: *s_min,
                            title,
                        });
                    }
                }
                in_title = false;
            }

            Ok(XmlEvent::End(e)) => match e.name().as_ref() {
                b"station" => cur_station = None,
                b"prog" => {
                    prog_start = None;
                    prog_end = None;
                }
                b"title" => in_title = false,
                _ => {}
            },

            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
    }

    for programs in result.values_mut() {
        programs.sort_by_key(|p| p.start_min);
    }

    result
}

fn fetch_radiko() -> Result<HashMap<String, Vec<ProgramInfo>>, String> {
    let body = ureq::get("https://radiko.jp/v3/program/today/JP22.xml")
        .set("User-Agent", "radio-tui/0.1")
        .set("X-Radiko-AreaId", "JP22")
        .call()
        .map_err(|e| format!("{}", e))?
        .into_string()
        .map_err(|e| format!("{}", e))?;

    let target_ids: Vec<&str> = DATA_SOURCES
        .iter()
        .filter_map(|s| {
            if let DataSource::Radiko(id) = s { Some(*id) } else { None }
        })
        .collect();

    Ok(parse_radiko_xml(&body, &target_ids))
}

// ─── NHK API v3 取得・解析 ────────────────────────────────────────────────────

/// ISO 8601 "2026-04-09T14:30:00+09:00" → ("14:30", 870)
fn parse_nhk_time(iso: &str) -> (String, u32) {
    // T の後ろ HH:MM を取り出す
    if let Some(t_pos) = iso.find('T') {
        let rest = &iso[t_pos + 1..];
        if rest.len() >= 5 {
            let h: u32 = rest[0..2].parse().unwrap_or(0);
            let m: u32 = rest[3..5].parse().unwrap_or(0);
            return (format!("{:02}:{:02}", h, m), h * 60 + m);
        }
    }
    ("??:??".to_string(), 0)
}

/// NHK API v3 papiPgDateRadio から NHK-FM 静岡の番組を取得
/// レスポンス: { "publication": [ { "startDate": "...", "endDate": "...", "title": "..." }, ... ] }
fn fetch_nhk_fm(api_key: &str) -> Result<Vec<ProgramInfo>, String> {
    let today = Local::now().format("%Y-%m-%d").to_string();
    // 静岡エリア: 220、NHK-FM サービス: r3
    let url = format!(
        "https://program-api.nhk.jp/v3/papiPgDateRadio?service=r3&area=220&date={}&key={}",
        today, api_key
    );

    let body = ureq::get(&url)
        .set("User-Agent", "radio-tui/0.1")
        .call()
        .map_err(|e| format!("HTTP: {}", e))?
        .into_string()
        .map_err(|e| format!("読み取り: {}", e))?;

    parse_nhk_json(&body)
}

fn parse_nhk_json(body: &str) -> Result<Vec<ProgramInfo>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("JSON解析失敗: {}", e))?;

    // レスポンス構造: { "publication": [...] } または直接配列
    let programs = v
        .get("publication")
        .and_then(|p| p.as_array())
        .or_else(|| v.as_array())
        .ok_or_else(|| {
            // エラーレスポンスのメッセージがあれば表示
            let msg = v
                .get("message")
                .or_else(|| v.get("error"))
                .and_then(|m| m.as_str())
                .unwrap_or("番組データが見つかりません");
            msg.to_string()
        })?;

    let mut result: Vec<ProgramInfo> = programs
        .iter()
        .filter_map(|item| {
            let start_iso = item.get("startDate")?.as_str()?;
            let end_iso = item.get("endDate")?.as_str()?;
            let title = item
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                return None;
            }
            let (start, start_min) = parse_nhk_time(start_iso);
            let (end, _) = parse_nhk_time(end_iso);
            Some(ProgramInfo { start, end, start_min, title })
        })
        .collect();

    result.sort_by_key(|p| p.start_min);
    Ok(result)
}

// ─── 現在番組の検索 ───────────────────────────────────────────────────────────

/// radiko 規約: 深夜5時前は 24+h で表現
fn now_min_radiko() -> u32 {
    let now = Local::now();
    let h = now.hour();
    let m = now.minute();
    let h = if h < 5 { h + 24 } else { h };
    h * 60 + m
}

fn find_current(programs: &[ProgramInfo], now_min: u32) -> usize {
    let mut best = 0;
    for (i, p) in programs.iter().enumerate() {
        if p.start_min <= now_min {
            best = i;
        }
    }
    best
}

// ─── App ─────────────────────────────────────────────────────────────────────

#[derive(PartialEq)]
enum Focus {
    Device,
    Station,
}

struct App {
    focus: Focus,
    device_index: usize,
    station_index: usize,
    playing: bool,
    playing_station: Option<usize>,
    child: Option<Child>,
    status: String,
    programs: Vec<ProgramData>,
    program_rx: Receiver<(usize, Result<Vec<ProgramInfo>, String>)>,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            // radiko 取得 (K-MIX, SBS)
            let radiko_data = fetch_radiko();

            // NHK-FM 取得
            let nhk_data: Result<Vec<ProgramInfo>, String> =
                match std::env::var("NHK_API_KEY") {
                    Ok(key) => fetch_nhk_fm(&key),
                    Err(_) => Err(
                        "NHK_API_KEY 未設定 (https://api-portal.nhk.or.jp/ で取得)".to_string(),
                    ),
                };

            for (idx, source) in DATA_SOURCES.iter().enumerate() {
                match source {
                    DataSource::Unavailable => {}
                    DataSource::Radiko(id) => {
                        let result = match &radiko_data {
                            Ok(data) => Ok(data.get(*id).cloned().unwrap_or_default()),
                            Err(e) => Err(e.clone()),
                        };
                        let _ = tx.send((idx, result));
                    }
                    DataSource::NhkFm => {
                        let _ = tx.send((idx, nhk_data.clone()));
                    }
                }
            }
        });

        let programs = DATA_SOURCES
            .iter()
            .map(|s| match s {
                DataSource::Unavailable => ProgramData::Unavailable,
                DataSource::Radiko(_) | DataSource::NhkFm => ProgramData::Loading,
            })
            .collect();

        App {
            focus: Focus::Device,
            device_index: 0,
            station_index: 0,
            playing: false,
            playing_station: None,
            child: None,
            status: String::from(
                "j/k: 移動  h/l: パネル切替  Enter: 再生  Space: 停止  q: 終了",
            ),
            programs,
            program_rx: rx,
        }
    }

    fn poll_programs(&mut self) {
        while let Ok((idx, result)) = self.program_rx.try_recv() {
            self.programs[idx] = match result {
                Ok(p) => ProgramData::Ready(p),
                Err(e) => ProgramData::FetchError(e),
            };
        }
    }

    fn move_up(&mut self) {
        match self.focus {
            Focus::Device => {
                if self.device_index > 0 { self.device_index -= 1; }
            }
            Focus::Station => {
                if self.station_index > 0 { self.station_index -= 1; }
            }
        }
    }

    fn move_down(&mut self) {
        match self.focus {
            Focus::Device => {
                if self.device_index < DEVICES.len() - 1 { self.device_index += 1; }
            }
            Focus::Station => {
                if self.station_index < STATIONS.len() - 1 { self.station_index += 1; }
            }
        }
    }

    fn play(&mut self) {
        self.stop();
        let device = &DEVICES[self.device_index];
        let station = &STATIONS[self.station_index];
        let cmd = format!(
            "rx_fm -f {} -M wbfm -c eu -s 200000 -r {} -g \"LNA=40,VGA=40,AMP=0\" -E dc -d \"driver=hackrf\" - 2>/dev/null | {} 2>/dev/null",
            station.freq_hz, device.sample_rate, device.sink_cmd
        );
        match Command::new("sh").arg("-c").arg(&cmd).process_group(0).spawn() {
            Ok(child) => {
                self.child = Some(child);
                self.playing = true;
                self.playing_station = Some(self.station_index);
                self.status =
                    format!("再生中: {} → {}  [Enter/q: 停止]", station.name, device.name);
            }
            Err(e) => {
                self.status = format!("エラー: {e}");
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGTERM) };
            let _ = child.wait();
        }
        self.playing = false;
        self.playing_station = None;
        self.status = String::from(
            "停止しました。  j/k: 移動  h/l: パネル切替  Enter: 再生  Space: 停止  q: 終了",
        );
    }
}

// ─── main / run ──────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    let result = run(&mut terminal, &mut app);

    app.stop();
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    loop {
        app.poll_programs();
        terminal.draw(|f| ui(f, app))?;

        if event::poll(Duration::from_millis(500))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') => {
                        if app.playing { app.stop(); } else { return Ok(()); }
                    }
                    KeyCode::Char('Q') => return Ok(()),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(());
                    }
                    KeyCode::Char('k') | KeyCode::Up => app.move_up(),
                    KeyCode::Char('j') | KeyCode::Down => app.move_down(),
                    KeyCode::Char('h') | KeyCode::Left => app.focus = Focus::Device,
                    KeyCode::Char('l') | KeyCode::Right => app.focus = Focus::Station,
                    KeyCode::Enter => app.play(),
                    KeyCode::Char(' ') => app.stop(),
                    _ => {}
                }
            }
        }
    }
}

// ─── UI ──────────────────────────────────────────────────────────────────────

fn ui(f: &mut Frame, app: &App) {
    let now = Local::now();
    let now_min = now_min_radiko();

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(10), Constraint::Length(3)])
        .split(f.area());

    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(root[0]);

    // --- デバイスパネル ---
    let device_items: Vec<ListItem> = DEVICES
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let prefix = if i == app.device_index && app.playing { "▶ " } else { "  " };
            ListItem::new(format!("{}{}", prefix, d.name))
        })
        .collect();

    let device_border = if app.focus == Focus::Device {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let device_list = List::new(device_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" デバイス ")
                .border_style(device_border),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).bold())
        .highlight_symbol("→ ");

    let mut device_state = ListState::default();
    device_state.select(Some(app.device_index));
    f.render_stateful_widget(device_list, panels[0], &mut device_state);

    // --- ラジオ局パネル ---
    let station_items: Vec<ListItem> = STATIONS
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let prefix = if Some(i) == app.playing_station { "▶ " } else { "  " };
            ListItem::new(format!("{}{}", prefix, s.name))
        })
        .collect();

    let station_border = if app.focus == Focus::Station {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let station_list = List::new(station_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" ラジオ局 ")
                .border_style(station_border),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).bold())
        .highlight_symbol("→ ");

    let mut station_state = ListState::default();
    station_state.select(Some(app.station_index));
    f.render_stateful_widget(station_list, panels[1], &mut station_state);

    // --- 番組表パネル ---
    let guide_idx = app.playing_station.unwrap_or(app.station_index);
    let station_name = STATIONS[guide_idx].name;
    let time_str = now.format("%H:%M").to_string();
    let guide_title = format!(" 番組表 ─ {}  [{}] ", station_name, time_str);

    let guide_border = if app.playing {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let guide_block = Block::default()
        .borders(Borders::ALL)
        .title(guide_title)
        .border_style(guide_border);

    match &app.programs[guide_idx] {
        ProgramData::Unavailable => {
            let p = Paragraph::new("このラジオ局の番組表は取得できません")
                .block(guide_block)
                .style(Style::default().fg(Color::DarkGray));
            f.render_widget(p, root[1]);
        }

        ProgramData::Loading => {
            let p = Paragraph::new("番組表を取得中...")
                .block(guide_block)
                .style(Style::default().fg(Color::Yellow));
            f.render_widget(p, root[1]);
        }

        ProgramData::FetchError(msg) => {
            let p = Paragraph::new(msg.as_str())
                .block(guide_block)
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true });
            f.render_widget(p, root[1]);
        }

        ProgramData::Ready(programs) => {
            let cur_idx = find_current(programs, now_min);

            let vis_start = cur_idx.saturating_sub(2);
            let vis_end = (vis_start + 8).min(programs.len());
            let vis_start = vis_end.saturating_sub(8).min(vis_start);

            let items: Vec<ListItem> = (vis_start..vis_end)
                .map(|i| {
                    let p = &programs[i];
                    let marker = if i == cur_idx { "▶" } else { " " };
                    let line = format!("{} {}-{}  {}", marker, p.start, p.end, p.title);
                    if i == cur_idx {
                        ListItem::new(line)
                            .style(Style::default().fg(Color::Black).bg(Color::Cyan).bold())
                    } else {
                        ListItem::new(line)
                    }
                })
                .collect();

            f.render_widget(List::new(items).block(guide_block), root[1]);
        }
    }

    // --- ステータスバー ---
    let status_style = if app.playing {
        Style::default().fg(Color::Green).bold()
    } else {
        Style::default().fg(Color::White)
    };

    let status = Paragraph::new(app.status.as_str())
        .block(Block::default().borders(Borders::ALL).title(" ステータス "))
        .style(status_style);
    f.render_widget(status, root[2]);
}
