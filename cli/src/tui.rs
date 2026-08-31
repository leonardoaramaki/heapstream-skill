//! ratatui live view for `heapstream allocs --summary`.
//!
//! Totals line, memory gauge (anon+swap out of device RAM), per-class table
//! with EMA rates and ▲ trend flags. Keys: q quit, s cycle sort, ↑/↓/PgUp/PgDn
//! scroll (scroll position survives refreshes — the table renders from an
//! offset we own, so repopulating never resets it).

use crate::stats::{fmt_bytes, mem_status, sorted_rows, trend_of, Sort};
use crate::Shared;
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Gauge, Paragraph, Row, Table, TableState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct RowView {
    fqcn: String,
    count: u64,
    bytes: u64,
    rate: String,
    trend: String,
    tag: &'static str,
}

pub fn run(
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    package: &str,
    interval: Duration,
    top: usize,
    initial_sort: Sort,
    start: Instant,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut terminal = ratatui::init();
    let res = run_inner(
        &mut terminal,
        &shared,
        &stop,
        package,
        interval,
        top,
        initial_sort,
        start,
        deadline,
    );
    ratatui::restore();
    res
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    terminal: &mut ratatui::DefaultTerminal,
    shared: &Mutex<Shared>,
    stop: &AtomicBool,
    package: &str,
    interval: Duration,
    top: usize,
    initial_sort: Sort,
    start: Instant,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut sort = initial_sort;
    let mut last_tick = Instant::now();
    let mut rows: Vec<RowView> = Vec::new();
    let mut totals = String::new();
    let mut mem: Option<(String, f64)> = None;
    let mut scroll: usize = 0;
    let mut need_refresh = true;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(());
        }
        {
            let s = shared.lock().unwrap();
            if s.end_line.is_some() || s.stream_died.is_some() {
                return Ok(());
            }
        }

        if need_refresh || last_tick.elapsed() >= interval {
            let dt = last_tick.elapsed().as_secs_f64().max(1e-6);
            last_tick = Instant::now();
            need_refresh = false;

            let mut s = shared.lock().unwrap();
            let rates = s.stats.snapshot_rates(dt);
            let elapsed = start.elapsed().as_secs_f64().max(1e-6);
            totals = format!(
                "allocations — {} events, {}, {:.0} ev/s",
                s.stats.total_events,
                fmt_bytes(s.stats.total_bytes as i64),
                s.stats.total_events as f64 / elapsed,
            );
            mem = mem_status(s.last_mem, s.mem_baseline);
            rows = sorted_rows(&s.stats.agg, top, sort, Some(&rates))
                .into_iter()
                .map(|(fqcn, a)| {
                    let info = rates.get(&fqcn);
                    let rate = info.map(|i| i.rate).unwrap_or(0.0);
                    let (trend, tag) = trend_of(info);
                    RowView {
                        fqcn,
                        count: a.count,
                        bytes: a.bytes,
                        rate: if rate >= 0.5 { format!("{rate:.0}") } else { String::new() },
                        trend,
                        tag,
                    }
                })
                .collect();
            scroll = scroll.min(rows.len().saturating_sub(1));
        }

        terminal.draw(|f| {
            let [totals_a, mem_a, table_a, footer_a] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .areas(f.area());

            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("allocations", Style::new().add_modifier(Modifier::BOLD)),
                    Span::raw(totals.trim_start_matches("allocations").to_string()),
                    Span::styled(
                        format!("   sort={}   ▲ = ≥2× own trailing rate", sort.name()),
                        Style::new().dim(),
                    ),
                ])),
                totals_a,
            );

            if let Some((text, frac)) = &mem {
                let color = if *frac >= 0.5 {
                    Color::Red
                } else if *frac >= 0.25 {
                    Color::Yellow
                } else {
                    Color::Green
                };
                f.render_widget(
                    Gauge::default()
                        .ratio(frac.clamp(0.0, 1.0))
                        .label(text.clone())
                        .gauge_style(Style::new().fg(color)),
                    mem_a,
                );
            }

            let header = Row::new(["Class", "Count", "Bytes", "Δ/s", "trend"])
                .style(Style::new().add_modifier(Modifier::BOLD));
            let body = rows.iter().map(|r| {
                let name_style = if r.tag == "hot" { Style::new().fg(Color::Red) } else { Style::new() };
                let trend_style = match r.tag {
                    "hot" => Style::new().fg(Color::Red),
                    "up" => Style::new().fg(Color::Yellow),
                    "down" => Style::new().dim(),
                    _ => Style::new(),
                };
                Row::new(vec![
                    Cell::from(r.fqcn.clone()).style(name_style),
                    Cell::from(r.count.to_string()),
                    Cell::from(fmt_bytes(r.bytes as i64)),
                    Cell::from(r.rate.clone()),
                    Cell::from(r.trend.clone()).style(trend_style),
                ])
            });
            let table = Table::new(
                body,
                [
                    Constraint::Fill(1),
                    Constraint::Length(10),
                    Constraint::Length(12),
                    Constraint::Length(8),
                    Constraint::Length(8),
                ],
            )
            .header(header)
            .column_spacing(2);
            let mut state = TableState::default();
            *state.offset_mut() = scroll;
            f.render_stateful_widget(table, table_a, &mut state);

            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" q ", Style::new().reversed()),
                    Span::raw(" quit  "),
                    Span::styled(" s ", Style::new().reversed()),
                    Span::raw(" sort  "),
                    Span::styled(" ↑/↓ ", Style::new().reversed()),
                    Span::raw(format!(" scroll   heapstream allocs — {package}")),
                ]))
                .style(Style::new().dim()),
                footer_a,
            );
        })?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(())
                    }
                    KeyCode::Char('s') => {
                        sort = sort.cycle();
                        need_refresh = true;
                    }
                    KeyCode::Up => scroll = scroll.saturating_sub(1),
                    KeyCode::Down => scroll = (scroll + 1).min(rows.len().saturating_sub(1)),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                    KeyCode::PageDown => scroll = (scroll + 10).min(rows.len().saturating_sub(1)),
                    KeyCode::Home => scroll = 0,
                    _ => {}
                }
            }
        }
    }
}
