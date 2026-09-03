//! ratatui live view for `heapstream probe --summary`: totals, the shared
//! memory gauge and chart, the per-target table (count, rate, p50, p99,
//! cpu%, main%, redundancy, bytes/call, flags) and a pane with the latest
//! slow calls. Keys: q quit, s cycle sort, m toggle chart, ↑/↓ scroll.

use crate::classify::{fmt_dur_us, sort_rows, summarize, Kind, ProbeSort, TargetSummary};
use crate::probe::ProbeShared;
use crate::probe_render::{fmt_call_args, recent_slow};
use crate::stats::{fmt_bytes, heap_gauge, mem_status};
use crate::tui::{mem_chart, mem_header};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[allow(clippy::too_many_arguments)]
pub fn run(
    shared: Arc<Mutex<ProbeShared>>,
    stop: Arc<AtomicBool>,
    package: &str,
    interval: Duration,
    top: usize,
    initial_sort: ProbeSort,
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
    shared: &Mutex<ProbeShared>,
    stop: &AtomicBool,
    package: &str,
    interval: Duration,
    top: usize,
    initial_sort: ProbeSort,
    start: Instant,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut sort = initial_sort;
    let mut last_tick = Instant::now();
    let mut rows: Vec<TargetSummary> = Vec::new();
    let mut slow: Vec<Line<'static>> = Vec::new();
    let mut totals = String::new();
    let mut mem: Option<(String, f64)> = None;
    let mut heap: Option<(String, f64)> = None;
    let mut mem_points: Vec<(f64, f64)> = Vec::new();
    let mut heap_points: Vec<(f64, f64)> = Vec::new();
    let mut show_chart = true;
    let mut scroll: usize = 0;
    let mut need_refresh = true;

    loop {
        if stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d) {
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
            let elapsed = start.elapsed().as_secs_f64();
            totals = format!(
                " — {} events across {} targets, {elapsed:.0}s",
                s.stats.total_events,
                s.stats.targets.values().filter(|t| t.count > 0).count()
            );
            mem = mem_status(s.mem.last, s.mem.baseline);
            heap = heap_gauge(s.mem.last);
            mem_points = s.mem.mem_history.clone();
            heap_points = s.mem.heap_history.clone();
            rows = summarize(&s.stats, &rates, elapsed);
            sort_rows(&mut rows, sort);
            rows.truncate(top);
            slow = recent_slow(&s.stats, 10)
                .into_iter()
                .map(|(label, call)| {
                    let args = fmt_call_args(&s.stats, &label, &call.args);
                    let mut spans = vec![
                        Span::styled(format!("{:>7.1}s ", call.elapsed), Style::new().dim()),
                        Span::styled(
                            format!("{:>9} ", fmt_dur_us(call.wall_us)),
                            Style::new().fg(Color::Yellow),
                        ),
                        Span::raw(format!("[{}] {label} ", call.thread)),
                        Span::styled(args, Style::new().dim()),
                    ];
                    if let Some(f) = call.stack.first() {
                        spans.push(Span::styled(format!("  at {f}"), Style::new().dim()));
                    }
                    Line::from(spans)
                })
                .collect();
            let overhead = s.stats.overhead_us;
            totals.push_str(&format!("   overhead {overhead:.1}µs/call"));
            scroll = scroll.min(rows.len().saturating_sub(1));
        }

        terminal.draw(|f| {
            let chart_h = if show_chart && mem_points.len() >= 2 {
                8
            } else {
                0
            };
            let slow_h = if slow.is_empty() {
                0
            } else {
                (slow.len() as u16 + 1).min(12)
            };
            let [totals_a, memtext_a, gauge_a, chart_a, table_a, slow_a, footer_a] =
                Layout::vertical([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(chart_h),
                    Constraint::Min(0),
                    Constraint::Length(slow_h),
                    Constraint::Length(1),
                ])
                .areas(f.area());

            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("probes", Style::new().add_modifier(Modifier::BOLD)),
                    Span::raw(totals.clone()),
                    Span::styled(
                        format!(
                            "   sort={}   B=blocked S=suspend-prefix !=too fast",
                            sort.name()
                        ),
                        Style::new().dim(),
                    ),
                ])),
                totals_a,
            );
            mem_header(f, memtext_a, gauge_a, heap.as_ref().or(mem.as_ref()));
            if chart_h > 0 {
                f.render_widget(mem_chart(&mem_points, &heap_points), chart_a);
            }

            let header = Row::new([
                "Target", "Calls", "/s", "p50", "p99", "cpu%", "main%", "redund", "B/call", "flags",
            ])
            .style(Style::new().add_modifier(Modifier::BOLD));
            let body = rows.iter().map(|r| {
                let name_style = if r.too_fast {
                    Style::new().dim()
                } else if r.classes.iter().any(|k| k.kind == Kind::Blocking) {
                    Style::new().fg(Color::Red)
                } else {
                    Style::new()
                };
                Row::new(vec![
                    Cell::from(r.label.clone()).style(name_style),
                    Cell::from(r.count.to_string()),
                    Cell::from(if r.rate >= 0.05 {
                        format!("{:.1}", r.rate)
                    } else {
                        String::new()
                    }),
                    Cell::from(fmt_dur_us(r.p.wall_p50)),
                    Cell::from(fmt_dur_us(r.p.wall_p99)),
                    Cell::from(format!("{:.0}", r.cpu_pct.min(999.0))),
                    Cell::from(format!("{:.0}", r.main_pct)),
                    Cell::from(
                        r.redundant_pct
                            .map(|p| format!("{p:.0}%"))
                            .unwrap_or_else(|| "-".into()),
                    ),
                    Cell::from(
                        r.bytes_per_call
                            .map(|b| fmt_bytes(b as i64))
                            .unwrap_or_else(|| "-".into()),
                    ),
                    Cell::from(r.flags()).style(if r.blocked {
                        Style::new().fg(Color::Yellow)
                    } else {
                        Style::new()
                    }),
                ])
            });
            let table = Table::new(
                body,
                [
                    Constraint::Fill(1),
                    Constraint::Length(8),
                    Constraint::Length(7),
                    Constraint::Length(8),
                    Constraint::Length(8),
                    Constraint::Length(5),
                    Constraint::Length(5),
                    Constraint::Length(6),
                    Constraint::Length(9),
                    Constraint::Length(5),
                ],
            )
            .header(header)
            .column_spacing(2);
            let mut state = TableState::default();
            *state.offset_mut() = scroll;
            f.render_stateful_widget(table, table_a, &mut state);

            if slow_h > 0 {
                let mut lines = vec![Line::from(Span::styled(
                    "Recent slow calls",
                    Style::new().add_modifier(Modifier::BOLD),
                ))];
                lines.extend(slow.iter().cloned());
                f.render_widget(Paragraph::new(lines), slow_a);
            }

            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" q ", Style::new().reversed()),
                    Span::raw(" quit  "),
                    Span::styled(" s ", Style::new().reversed()),
                    Span::raw(" sort  "),
                    Span::styled(" m ", Style::new().reversed()),
                    Span::raw(" chart  "),
                    Span::styled(" ↑/↓ ", Style::new().reversed()),
                    Span::raw(format!(" scroll   heapstream probe — {package}")),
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
                    KeyCode::Char('m') => show_chart = !show_chart,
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
