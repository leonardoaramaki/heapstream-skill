//! ratatui live view for `heapstream allocs --summary`.
//!
//! Totals line, memory gauge (anon+swap out of device RAM), a realtime
//! memory chart fed by the agent's ~1/s MEM reports, and the per-class table
//! with EMA rates and ▲ trend flags. Keys: q quit, s cycle sort, m toggle
//! chart, ↑/↓/PgUp/PgDn scroll (scroll position survives refreshes — the
//! table renders from an offset we own, so repopulating never resets it).

use crate::stats::{fmt_bytes, heap_gauge, mem_status, sorted_rows, trend_of, Sort};
use crate::Shared;
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Cell, Chart, Dataset, Gauge, GraphType, Paragraph, Row, Table, TableState,
};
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
    let mut heap: Option<(String, f64)> = None;
    let mut mem_points: Vec<(f64, f64)> = Vec::new();
    let mut heap_points: Vec<(f64, f64)> = Vec::new();
    let mut show_chart = true;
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
            heap = heap_gauge(s.last_mem);
            mem_points = s.mem_history.clone();
            heap_points = s.heap_history.clone();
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
                        rate: if rate >= 0.5 {
                            format!("{rate:.0}")
                        } else {
                            String::new()
                        },
                        trend,
                        tag,
                    }
                })
                .collect();
            scroll = scroll.min(rows.len().saturating_sub(1));
        }

        terminal.draw(|f| {
            let chart_h = if show_chart && mem_points.len() >= 2 {
                9
            } else {
                0
            };
            let [totals_a, memtext_a, gauge_a, chart_a, table_a, footer_a] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(chart_h),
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

            // Memory: a text line, then the growth bar on its own line so
            // the fill/track contrast stays readable (a long label centered
            // inside the Gauge renders as a flat highlight strip). The bar
            // tracks the managed heap's growth toward its effective limit
            // (heapgrowthlimit / heapsize-with-largeHeap) when the agent
            // reports it; otherwise it falls back to anon+swap out of RAM.
            // Thresholds mark OOM proximity: ≥60% yellow, ≥80% red.
            mem_header(f, memtext_a, gauge_a, heap.as_ref().or(mem.as_ref()));

            if chart_h > 0 {
                f.render_widget(mem_chart(&mem_points, &heap_points), chart_a);
            }

            let header = Row::new(["Class", "Count", "Bytes", "Δ/s", "trend"])
                .style(Style::new().add_modifier(Modifier::BOLD));
            let body = rows.iter().map(|r| {
                let name_style = if r.tag == "hot" {
                    Style::new().fg(Color::Red)
                } else {
                    Style::new()
                };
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
                    Span::styled(" m ", Style::new().reversed()),
                    Span::raw(" chart  "),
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

/// Memory text line + growth gauge (shared with the probe TUI). Thresholds
/// mark OOM proximity: ≥60% yellow, ≥80% red.
pub(crate) fn mem_header(
    f: &mut ratatui::Frame,
    text_area: ratatui::layout::Rect,
    gauge_area: ratatui::layout::Rect,
    status: Option<&(String, f64)>,
) {
    if let Some((text, frac)) = status {
        let color = if *frac >= 0.8 {
            Color::Red
        } else if *frac >= 0.6 {
            Color::Yellow
        } else {
            Color::Green
        };
        f.render_widget(Paragraph::new(text.clone()), text_area);
        f.render_widget(
            Gauge::default()
                .ratio(frac.clamp(0.0, 1.0))
                .label(format!("{:.1}%", frac * 100.0))
                .use_unicode(true)
                .gauge_style(Style::new().fg(color).bg(Color::DarkGray)),
            gauge_area,
        );
    }
}

/// Realtime memory chart: anon+swap (cyan) and, when the agent reports it,
/// java+native heap (magenta) over the stream's lifetime. Y-bounds hug the
/// observed range across both series so ups AND downs stay visible even
/// when the absolute footprint dwarfs the variation.
pub(crate) fn mem_chart<'a>(points: &'a [(f64, f64)], heap_points: &'a [(f64, f64)]) -> Chart<'a> {
    let (x0, x1) = (points.first().unwrap().0, points.last().unwrap().0.max(1.0));
    let (mut y0, mut y1) = points
        .iter()
        .chain(heap_points.iter())
        .fold((f64::MAX, f64::MIN), |(lo, hi), &(_, y)| {
            (lo.min(y), hi.max(y))
        });
    // Pad the range; a flat line still needs non-zero height to render.
    let pad = ((y1 - y0) * 0.1).max(1.0);
    y0 = (y0 - pad).max(0.0);
    y1 += pad;

    let fmt_t = |t: f64| -> String {
        let t = t as u64;
        format!("{}:{:02}", t / 60, t % 60)
    };
    let x_labels = vec![
        Span::styled(fmt_t(x0), Style::new().dim()),
        Span::styled(fmt_t((x0 + x1) / 2.0), Style::new().dim()),
        Span::styled(fmt_t(x1), Style::new().dim()),
    ];
    let y_labels = vec![
        Span::styled(format!("{y0:.0} MiB"), Style::new().dim()),
        Span::styled(format!("{:.0} MiB", (y0 + y1) / 2.0), Style::new().dim()),
        Span::styled(format!("{y1:.0} MiB"), Style::new().dim()),
    ];

    let mut datasets = vec![Dataset::default()
        .name("anon+swap")
        .marker(Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::new().fg(Color::Cyan))
        .data(points)];
    if heap_points.len() >= 2 {
        datasets.push(
            Dataset::default()
                .name("heap (java+native)")
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::new().fg(Color::Magenta))
                .data(heap_points),
        );
    }

    Chart::new(datasets)
        // Default legend constraints hide it at this chart height; allow up
        // to half the area so the series names always show.
        .hidden_legend_constraints((Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)))
        .x_axis(
            Axis::default()
                .bounds([x0, x1])
                .labels(x_labels)
                .style(Style::new().dim()),
        )
        .y_axis(
            Axis::default()
                .bounds([y0, y1])
                .labels(y_labels)
                .style(Style::new().dim()),
        )
}
