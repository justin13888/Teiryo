//! The tabbed detail pane: Trend, Activity, Health.
//!
//! Unlike the modal screens this replaced, the pane holds no data of its own —
//! it renders whatever the app last loaded, and the event loop reloads that on
//! every daemon update, so the pane stays live rather than freezing at the
//! moment it was opened.

use chrono::{DateTime, Utc};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

use teiryo_core::domain::{ClientKind, PollOutcome, PollTrigger, QuotaUnit, WindowScope};
use teiryo_core::{AccountId, PollEvent, PollSchedule, ProviderHealth, WindowRollover, WindowView};

use crate::app::{App, DetailTab, Pane, TimeRange, Trend};
use crate::metrics;
use crate::metrics::{Boundary, BoundaryKind};
use crate::ui::charts;
use crate::ui::dashboard::rate_interval;
use crate::ui::format::{
    cells, format_countdown, format_elapsed, format_span, outcome_text, pad_to_cells,
    trigger_glyph, truncate, usage_text,
};
use crate::ui::theme;

/// Render the detail pane into `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, app: &mut App, now: DateTime<Utc>) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::border(app.focus == Pane::Detail))
        .title(tab_bar(app))
        .title_bottom(footer(app, now));
    let viewport = block.inner(area);
    match app.detail {
        DetailTab::Trend => {
            // A chart is drawn to fit, on both axes; only text rows overflow.
            app.set_detail_bounds(0, 0);
            charts::render(frame, area, block, app, now);
        }
        DetailTab::Activity => render_activity(frame, area, block, app, viewport, now),
        DetailTab::Health => render_health(frame, area, block, app, viewport, now),
    }
}

/// Clamp the pane's offsets to what `lines` actually overflow the viewport by,
/// and hand back the (y, x) to draw at. The renderer is the only place that
/// knows both the content and the viewport, so it is where the bounds for the
/// next scroll are established.
fn fit_scroll(app: &mut App, lines: &[Line<'_>], viewport: Rect) -> (u16, u16) {
    let widest = lines.iter().map(Line::width).max().unwrap_or(0);
    app.set_detail_bounds(
        widest.saturating_sub(viewport.width as usize),
        lines.len().saturating_sub(viewport.height as usize),
    );
    (
        app.detail_scroll.min(u16::MAX as usize) as u16,
        app.detail_hscroll.min(u16::MAX as usize) as u16,
    )
}

/// The tab strip, rendered as the pane's title so it costs no extra row.
fn tab_bar(app: &App) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in DetailTab::ALL.iter().enumerate() {
        let style = if *tab == app.detail {
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            theme::dim()
        };
        spans.push(Span::styled(format!("{} {}", i + 1, tab.label()), style));
        spans.push(Span::raw("  "));
    }
    Line::from(spans)
}

/// Per-tab summary line along the pane's bottom border.
fn footer(app: &App, now: DateTime<Utc>) -> Line<'static> {
    match app.detail {
        DetailTab::Trend => trend_footer(app, now),
        DetailTab::Activity => Line::from(Span::styled(
            format!(
                " {} polls · j/k select · Enter or click details · < > across ",
                app.activity.len()
            ),
            theme::dim(),
        )),
        DetailTab::Health => Line::from(Span::styled(
            format!(" {} provider(s) ", app.health.len()),
            theme::dim(),
        )),
    }
}

fn trend_footer(app: &App, now: DateTime<Utc>) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for range in TimeRange::ALL {
        let style = if range == app.range {
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::dim()
        };
        spans.push(Span::styled(range.label(), style));
        spans.push(Span::raw(" "));
    }
    // A panned chart is no longer showing the present, which the series alone
    // cannot say — the line simply stops earlier than usual.
    let until = app.trend_until(now);
    if until < now {
        spans.push(Span::styled(
            format!("· ends {} · g for now ", format_elapsed(until, now)),
            Style::default().fg(theme::WARN),
        ));
    }
    // Scrolling back stops at the first stored point rather than running on
    // into empty time; without this the chart would just refuse to move, which
    // reads as a stuck key.
    if app.trend_at_oldest() {
        spans.push(Span::styled("· start of history ", theme::dim()));
    }
    // The same series the chart draws, so the counts cannot describe a window
    // the pane is no longer showing.
    if let Some(trend) = app.charted_trend() {
        let peak = trend
            .snapshots
            .iter()
            .map(|s| s.used)
            .fold(f64::NEG_INFINITY, f64::max);
        if peak.is_finite() {
            spans.push(Span::styled(
                format!("· {} pts · peak {peak:.0}", trend.snapshots.len()),
                theme::dim(),
            ));
        }
        // The rules are easy to miss on a busy chart, and a surprise reset is
        // worth stating in words rather than leaving to a color.
        let resets = charted_rollovers(trend).count();
        if resets > 0 {
            spans.push(Span::styled(format!(" · {resets} reset(s)"), theme::dim()));
            let surprises = charted_rollovers(trend)
                .filter(|r| r.kind.is_surprise())
                .count();
            if surprises > 0 {
                spans.push(Span::styled(
                    format!(" · {surprises} unexpected"),
                    Style::default().fg(theme::BOUNDARY_SURPRISE),
                ));
            }
        }
    }
    if let Some((status, view)) = app.selected_window() {
        spans.push(Span::styled(
            format!(" · now {}", usage_text(&view.window)),
            theme::dim(),
        ));
        let effective = metrics::effective_window(view, now);
        // Same mark the row's own numbers carry: the window's start is known
        // only to within a bracket comparable to the window itself.
        let mark = match effective.as_ref() {
            Some(w) if metrics::start_is_uncertain(w) => "~",
            _ => "",
        };
        if let Some(pace) = effective.as_ref().and_then(|w| metrics::pace(w, now)) {
            spans.push(Span::styled(
                format!(" · pace {mark}{pace:.2}×"),
                theme::dim(),
            ));
        }
        // Named for what separates it from the pace beside it: that one is the
        // average since the window opened, this one only the recent end of it.
        let points = app.recent_points(&status.account.id, &view.window.id);
        let max_gap = metrics::gap_tolerance(status.configured_interval_secs);
        if let Some((window, recent)) = effective
            .as_ref()
            .and_then(|w| metrics::estimate_rate(w, points, max_gap, now).map(|rate| (w, rate)))
        {
            spans.push(Span::styled(
                format!(" · lately {:.2}× {}", recent.pace, rate_interval(&recent)),
                theme::dim(),
            ));
            if let Some(projection) = metrics::project(window, &recent, now) {
                let at = projection.at_reset;
                spans.push(Span::styled(
                    format!(
                        " · →{:.0}% ({:.0}–{:.0}%)",
                        at.mid * 100.0,
                        at.low * 100.0,
                        at.high * 100.0
                    ),
                    theme::dim(),
                ));
            }
        }
        if let Some(note) = &view.hint.note {
            spans.push(Span::styled(
                format!(" · {}", truncate(note, 32)),
                Style::default().fg(theme::WARN),
            ));
        }
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// The rules drawn over the trend: where the live window began, where it
/// ends, and every stored boundary inside the drawn interval.
///
/// `from`/`until` are the edges of what is *drawn*; `now` is when the question
/// is asked. Panning moves the first pair and not the second, and only `now`
/// may decide which window is the live one. `effective_window`'s single
/// `now`-dependent term is its `not_after <= now` filter, so resolving at a
/// panned `until` would silently reject the daemon's evidence and fall the
/// `CurrentStart` rule back to `reset_at - span` — an instant inside the
/// *previous* window instance, drawn only because the anchor was dropped, and
/// disagreeing with the footer beside it, which resolves at `now`.
pub(super) fn trend_rules(
    view: Option<&WindowView>,
    rollovers: &[WindowRollover],
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<Boundary> {
    view.map(|view| {
        metrics::boundaries(
            &view.window.id,
            metrics::effective_window(view, now).as_ref(),
            rollovers,
            from,
            until,
        )
    })
    .unwrap_or_default()
}

/// Upper bound of the y axis: the published limit where there is one, else
/// enough headroom above the peak to keep the line off the top border.
pub(super) fn y_bound(trend: &Trend) -> f64 {
    let peak = trend
        .snapshots
        .iter()
        .map(|s| s.used)
        .fold(f64::NEG_INFINITY, f64::max);
    let limit = trend.snapshots.last().and_then(|s| s.limit);
    // Never below the peak: a provider reporting over its own limit should
    // show the overshoot rather than have the line silently clipped flat.
    let headroom = if peak.is_finite() && peak > 0.0 {
        peak * 1.05
    } else {
        0.0
    };
    match (trend.snapshots.last().map(|s| s.unit), limit) {
        (Some(QuotaUnit::Percent), _) => 100.0_f64.max(headroom),
        (_, Some(limit)) if limit > 0.0 => limit.max(headroom),
        _ if headroom > 0.0 => headroom,
        _ => 1.0,
    }
}

/// The loaded page's rollovers that belong to the window being charted.
///
/// `Request::History` accepts `window: None`, in which case the daemon answers
/// for every window on the account. The pane only ever asks about one, but
/// filtering here keeps the markers and the footer count agreeing with
/// [`metrics::boundaries`], which does the same.
pub(super) fn charted_rollovers(trend: &Trend) -> impl Iterator<Item = &WindowRollover> {
    trend.rollovers.iter().filter(|r| r.window == trend.window)
}

/// Widest slice of empty future the chart will grow to show the upcoming
/// reset, as a fraction of the visible range.
///
/// Without a ceiling a weekly window would squash a `1h` chart's whole history
/// into the leftmost column to make room for a reset three days out. Past that
/// point the countdown on the window's own row is the better answer, and the
/// rule is simply dropped.
const FUTURE_LEAD_MAX: f64 = 0.20;

/// How far past the right edge the axis should reach, in x units, to fit the
/// upcoming reset — `0.0` when there is none, when it is too far out to be
/// worth the room, or when the chart is panned.
///
/// A panned view is deliberately excluded: it is not showing the present, so
/// the *current* window's reset is not the boundary next to its right edge, and
/// drawing it there would place a future instant in the middle of the past.
pub(super) fn future_lead(
    rules: &[Boundary],
    span: f64,
    x_of: impl Fn(DateTime<Utc>) -> f64,
    live: bool,
) -> f64 {
    if !live {
        return 0.0;
    }
    rules
        .iter()
        .find(|b| b.kind == BoundaryKind::UpcomingReset)
        .map(|b| x_of(b.at) - span)
        .filter(|lead| *lead > 0.0 && *lead <= span * FUTURE_LEAD_MAX)
        .unwrap_or(0.0)
}

/// A vertical rule at `x`, as points a scatter dataset can draw.
///
/// ratatui has no vline primitive. Braille dots spaced up the y axis read as a
/// dotted rule, which keeps it distinct from both the solid series and the
/// dotted horizontal threshold.
pub(super) fn vrule(x: f64, y_max: f64) -> Vec<(f64, f64)> {
    const DOTS: usize = 24;
    (0..=DOTS)
        .map(|i| (x, y_max * i as f64 / DOTS as f64))
        .collect()
}

/// Color for a boundary rule. Scheduled rollovers recede into the background;
/// the live window's own edges match its series; anything the provider did not
/// advertise is flagged.
pub(super) fn rule_color(kind: BoundaryKind) -> Color {
    match kind {
        BoundaryKind::Rollover => theme::BOUNDARY,
        BoundaryKind::Surprise => theme::BOUNDARY_SURPRISE,
        BoundaryKind::CurrentStart | BoundaryKind::UpcomingReset => theme::BOUNDARY_LIVE,
    }
}

/// Axis labels for an x extent of `total` seconds starting at `left`, counted
/// against *now* rather than against the edges — on a panned chart the two
/// differ, and "now" on the right of a view that ends three days ago would be
/// a lie. When the axis has been extended to reach an upcoming reset the right
/// label runs forwards instead, as `+1h`.
pub(super) fn x_labels(left: DateTime<Utc>, total: f64, now: DateTime<Utc>) -> Vec<Line<'static>> {
    let at = |fraction: f64| {
        let ts = left + chrono::Duration::seconds((total * fraction) as i64);
        let delta = (ts - now).num_seconds();
        let text = match delta {
            // A live chart's right edge is the instant its series was
            // fetched, which the frame drawing it trails by up to a refresh.
            // That is the present to anyone reading the axis; `-1s` is not
            // a distinction it can make.
            d if d.abs() < 60 => "now".to_owned(),
            d if d < 0 => format!(
                "-{}",
                format_countdown(now - chrono::Duration::seconds(d), now)
            ),
            d => format!(
                "+{}",
                format_countdown(now + chrono::Duration::seconds(d), now)
            ),
        };
        Line::from(Span::styled(text, theme::dim()))
    };
    vec![at(0.0), at(0.5), at(1.0)]
}

pub(super) fn y_labels(y_max: f64) -> Vec<Line<'static>> {
    [0.0, y_max / 2.0, y_max]
        .into_iter()
        .map(|v| Line::from(Span::styled(format!("{v:.0}"), theme::dim())))
        .collect()
}

fn render_activity(
    frame: &mut Frame<'_>,
    area: Rect,
    block: Block<'static>,
    app: &mut App,
    viewport: Rect,
    now: DateTime<Utc>,
) {
    app.activity_list_area = Rect::ZERO;
    app.activity_details_area = Rect::ZERO;
    if app.activity.is_empty() {
        app.set_detail_bounds(0, 0);
        frame.render_widget(placeholder("no polls recorded yet", block), area);
        return;
    }
    frame.render_widget(block, area);
    let selected = app.activity_index();
    // Beside the log where there is room for both to be read; in its place
    // where there is not, until it is shut again.
    let (list, details) = match selected.filter(|_| app.activity_details) {
        Some(_) if viewport.width >= DETAILS_BESIDE_MIN_WIDTH => {
            let [list, details] =
                Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .areas(viewport);
            (list, Some(details))
        }
        Some(_) => (Rect::ZERO, Some(viewport)),
        None => (viewport, None),
    };

    if list.height > 0 {
        // Bring a cursor that moved back into view: just inside whichever
        // edge it left by.
        if let Some(index) = selected.filter(|_| app.activity_follow) {
            let rows = usize::from(list.height);
            if index < app.detail_scroll {
                app.detail_scroll = index;
            } else if index >= app.detail_scroll + rows {
                app.detail_scroll = index + 1 - rows;
            }
        }
        // A Paragraph rather than a List: the rows are wider than most
        // terminals, and only a Paragraph can be scrolled sideways to reach
        // the rest of them.
        let lines: Vec<Line<'static>> = app
            .activity
            .iter()
            .enumerate()
            .map(|(i, event)| {
                let line = activity_line(event, app.account_name(&event.account), now);
                if Some(i) == selected {
                    line.patch_style(theme::selected())
                } else {
                    line
                }
            })
            .collect();
        let scroll = fit_scroll(app, &lines, list);
        frame.render_widget(Paragraph::new(lines).scroll(scroll), list);
        app.activity_list_area = list;
    }
    app.activity_follow = false;

    if let (Some(area), Some(event)) = (details, app.activity_selected()) {
        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(theme::border(app.focus == Pane::Detail))
            .title(Span::styled(" Details ", theme::heading()));
        let inner = block.inner(area);
        let lines = details_lines(event, app.account_name(&event.account), now);
        // Wrapped, so a row is as many as its width needs; the error text is
        // the line most likely to run long.
        let width = usize::from(inner.width.max(1));
        let rows: usize = lines
            .iter()
            .map(|l| wrapped_rows(&l.to_string(), width))
            .sum();
        app.set_details_bounds(rows.saturating_sub(usize::from(inner.height)));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false })
                .scroll((app.details_scroll.min(u16::MAX as usize) as u16, 0)),
            area,
        );
        app.activity_details_area = area;
    }
}

/// Rows `text` takes wrapped at `width` the way the Details pane wraps it: by
/// word, breaking only a word too long for a row on its own.
///
/// Counting cells over the width instead undercounts — a word-wrapped row
/// ends short wherever the next word would not fit — and the scroll bound
/// built on it left the tail of a long error out of reach.
fn wrapped_rows(text: &str, width: usize) -> usize {
    let width = width.max(1);
    let mut rows = 1;
    let mut used = 0;
    for word in text.split(' ') {
        let word_width = cells(word);
        let needed = if used == 0 {
            word_width
        } else {
            used + 1 + word_width
        };
        if needed <= width {
            used = needed;
        } else if word_width <= width {
            rows += 1;
            used = word_width;
        } else {
            // A word longer than a row: whatever is on this row stays, and
            // the word fills rows of its own.
            if used > 0 {
                rows += 1;
            }
            rows += (word_width - 1) / width;
            used = word_width - (word_width - 1) / width * width;
        }
    }
    rows
}

/// Narrowest pane that sets Details beside the log rather than over it.
const DETAILS_BESIDE_MIN_WIDTH: u16 = 90;

/// Everything a poll event carries, one field to a line.
pub(super) fn details_lines(
    event: &PollEvent,
    account: String,
    now: DateTime<Utc>,
) -> Vec<Line<'static>> {
    let field = |name: &str, value: String, style: Style| {
        Line::from(vec![
            Span::styled(format!(" {name:<9}"), theme::dim()),
            Span::styled(value, style),
        ])
    };
    let plain = Style::default();
    let local = event.ts.with_timezone(&chrono::Local);
    let (outcome, failed) = match &event.outcome {
        PollOutcome::Success { windows } => (
            format!(
                "ok · {} window{}",
                windows.len(),
                if windows.len() == 1 { "" } else { "s" }
            ),
            false,
        ),
        PollOutcome::AuthError(_) => ("auth error".to_owned(), true),
        PollOutcome::NetworkError(_) => ("network error".to_owned(), true),
        PollOutcome::SchemaDrift(_) => ("schema drift".to_owned(), true),
        PollOutcome::RateLimited { .. } => ("rate limited".to_owned(), true),
    };
    let mut lines = vec![
        field("poll", event.id.to_string(), plain),
        field(
            "time",
            format!(
                "{} local · {} UTC · {}",
                local.format("%Y-%m-%d %H:%M:%S"),
                event.ts.format("%H:%M:%S"),
                format_elapsed(event.ts, now)
            ),
            plain,
        ),
        field("provider", event.provider.clone(), plain),
        field("account", account, plain),
        field("id", event.account.to_string(), plain),
        field(
            "trigger",
            match &event.trigger {
                PollTrigger::Scheduled => "scheduled".to_owned(),
                PollTrigger::Startup => "daemon startup".to_owned(),
                PollTrigger::Manual {
                    client: ClientKind::Tui,
                } => "manual, from the TUI".to_owned(),
                PollTrigger::Manual {
                    client: ClientKind::Other(name),
                } => format!("manual, from {name}"),
            },
            plain,
        ),
        field(
            "outcome",
            outcome,
            Style::default().fg(if failed { theme::CRIT } else { theme::OK }),
        ),
    ];
    if let Some(message) = event.outcome.error_message() {
        lines.push(field(
            "error",
            message.to_owned(),
            Style::default().fg(theme::CRIT),
        ));
    }
    if let PollOutcome::RateLimited { retry_after } = &event.outcome {
        lines.push(field(
            "retry",
            retry_after.map_or_else(
                || "no delay suggested".to_owned(),
                |d| {
                    format!(
                        "after {}",
                        format_span(chrono::Duration::from_std(d).unwrap_or_default())
                    )
                },
            ),
            plain,
        ));
    }
    lines.push(field("latency", format!("{} ms", event.latency_ms), plain));
    if let PollOutcome::Success { windows } = &event.outcome {
        for window in windows {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled(format!(" {}", window.label), theme::heading()),
                Span::styled(format!("  {}", window.id), theme::dim()),
            ]));
            let scope = match &window.scope {
                WindowScope::AccountWide => "account-wide".to_owned(),
                WindowScope::Model(model) => format!("model {model}"),
            };
            let span = window.span().map_or_else(
                || "rolling".to_owned(),
                |s| format!("rolling {}", format_span(s)),
            );
            lines.push(field("scope", format!("{scope} · {span}"), plain));
            lines.push(field("used", usage_text(window), plain));
            lines.push(field(
                "resets",
                window.reset_at.map_or_else(
                    || "not published".to_owned(),
                    |at| {
                        format!(
                            "{} local · {}",
                            at.with_timezone(&chrono::Local).format("%a %m-%d %H:%M"),
                            if at > now {
                                format!("in {}", format_countdown(at, now))
                            } else {
                                format!("{} ago", format_countdown(now + (now - at), now))
                            }
                        )
                    },
                ),
                plain,
            ));
        }
    }
    lines
}

fn activity_line(event: &PollEvent, account: String, now: DateTime<Utc>) -> Line<'static> {
    let (text, failed) = outcome_text(event);
    Line::from(vec![
        Span::styled(format!(" {} ", trigger_glyph(&event.trigger)), theme::dim()),
        Span::styled(event.ts.format("%H:%M:%S").to_string(), theme::dim()),
        // Padded in cells like the label column, not by `format!`'s char
        // count: mixing the two is how a cell-truncated string ends up
        // char-padded and the row's later columns shift.
        Span::raw(format!("  {}", pad_to_cells(&truncate(&account, 21), 22))),
        Span::styled(
            pad_to_cells(&truncate(&text, 39), 40),
            Style::default().fg(if failed { theme::CRIT } else { theme::OK }),
        ),
        Span::styled(format!("{:>7}ms", event.latency_ms), theme::dim()),
        Span::styled(format!("  {}", format_elapsed(event.ts, now)), theme::dim()),
    ])
}

fn render_health(
    frame: &mut Frame<'_>,
    area: Rect,
    block: Block<'static>,
    app: &mut App,
    viewport: Rect,
    now: DateTime<Utc>,
) {
    if app.health.is_empty() {
        app.set_detail_bounds(0, 0);
        frame.render_widget(placeholder("no provider health reported", block), area);
        return;
    }
    let mut lines = Vec::new();
    for provider in &app.health {
        lines.push(provider_line(provider));
        lines.extend(account_lines(provider, |id| app.account_name(id), now));
    }
    // Unwrapped, unlike before: a wrapped line has no columns to the right, so
    // wrapping and a sideways scroll cannot both be right. Scrolling is the
    // better of the two here — it reaches the tail of a long provider error
    // without reflowing the provider→account indentation that carries the
    // hierarchy, and it works the same way as the Activity tab next door.
    let scroll = fit_scroll(app, &lines, viewport);
    frame.render_widget(Paragraph::new(lines).block(block).scroll(scroll), area);
}

fn provider_line(provider: &ProviderHealth) -> Line<'static> {
    let healthy = provider.consecutive_failures == 0 && provider.discovery_error.is_none();
    let mut spans = vec![
        Span::styled(
            if healthy { " ● " } else { " ▲ " },
            Style::default().fg(if healthy { theme::OK } else { theme::CRIT }),
        ),
        Span::styled(
            provider.provider.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {} account{}",
                provider.accounts.len(),
                if provider.accounts.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ),
            theme::dim(),
        ),
    ];
    if let Some(error) = &provider.discovery_error {
        spans.push(Span::styled(
            format!("  discovery failed: {error}"),
            Style::default().fg(theme::CRIT),
        ));
    }
    Line::from(spans)
}

fn account_lines(
    provider: &ProviderHealth,
    name: impl Fn(&AccountId) -> String,
    now: DateTime<Utc>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for account in &provider.accounts {
        let healthy = account.consecutive_failures == 0;
        let archived = account.schedule == PollSchedule::Archived;
        let mut spans = vec![
            Span::raw("     "),
            if archived {
                Span::styled("—   ", theme::dim())
            } else {
                Span::styled(
                    if healthy { "ok  " } else { "fail" },
                    Style::default().fg(if healthy { theme::OK } else { theme::CRIT }),
                )
            },
            Span::raw(format!(
                "  {}",
                pad_to_cells(&truncate(&name(&account.account), 23), 24)
            )),
        ];
        if !healthy {
            spans.push(Span::styled(
                format!("{} consecutive  ", account.consecutive_failures),
                Style::default().fg(theme::CRIT),
            ));
        }
        // What the daemon says the task is doing, never inferred here.
        let mut pause_reason = None;
        match &account.schedule {
            PollSchedule::Polling {
                interval_secs,
                next_poll_at,
            } => {
                spans.push(Span::styled(
                    format!("every {interval_secs}s"),
                    theme::dim(),
                ));
                if let Some(next) = next_poll_at {
                    spans.push(Span::styled(
                        format!(", next {}", format_countdown(*next, now)),
                        theme::dim(),
                    ));
                }
            }
            PollSchedule::Paused {
                reason,
                next_recheck_at,
            } => {
                let retry = next_recheck_at.map_or_else(
                    || "retrying".to_owned(),
                    |at| format!("retrying in {}", format_countdown(at, now)),
                );
                spans.push(Span::styled(
                    format!("paused, {retry}"),
                    Style::default().fg(theme::WARN),
                ));
                pause_reason = Some(reason);
            }
            PollSchedule::Disabled => spans.push(Span::styled("disabled", theme::dim())),
            PollSchedule::Archived => spans.push(Span::styled("archived", theme::dim())),
            PollSchedule::Unregistered => {}
        }
        if let Some(ts) = account.last_poll_ts {
            spans.push(Span::styled(
                format!("  last {}", format_elapsed(ts, now)),
                theme::dim(),
            ));
        }
        lines.push(Line::from(spans));
        // Errors get their own wrapped line rather than being truncated off
        // the right edge of the row above.
        if let Some(error) = &account.last_error {
            lines.push(Line::from(Span::styled(
                format!("       {error}"),
                Style::default().fg(theme::CRIT),
            )));
        }
        // A pause can outlive the poll that started it with a newer reason —
        // a renewal that failed since — and that one is the actionable one.
        if let Some(reason) = pause_reason.filter(|r| Some(*r) != account.last_error.as_ref()) {
            lines.push(Line::from(Span::styled(
                format!("       paused: {reason}"),
                Style::default().fg(theme::WARN),
            )));
        }
    }
    lines
}

pub(super) fn placeholder(text: &str, block: Block<'static>) -> Paragraph<'static> {
    Paragraph::new(Line::from(Span::styled(format!(" {text}"), theme::dim())))
        .block(block)
        .wrap(Wrap { trim: true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use teiryo_core::{AccountHealth, AccountId, PollId, PollOutcome, PollTrigger};

    use crate::ui::format::cells;
    use teiryo_core::domain::{QuotaWindow, ResetKind, WindowId, WindowScope};
    use teiryo_core::rollover::ObservedStart;
    use teiryo_core::{BarStyle, RenderHint};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 21, 12, 0, 0).unwrap()
    }

    /// The shapes of provider-supplied text a `char` count reads wrong: CJK at
    /// two cells a char, a variation-selector pair that is zero cells plus one
    /// yet draws two, and a ZWJ sequence that is one grapheme of eight. Each
    /// appears short enough to be padded and long enough to be truncated, so
    /// both halves of `pad_to_cells(&truncate(..))` are exercised.
    const WIDE: [&str; 3] = [
        "東京東京",
        "\u{2764}\u{FE0F}\u{2764}\u{FE0F}",
        "👨\u{200D}👩\u{200D}👧\u{200D}👦",
    ];

    /// Both lengths of each wide input: one that fits a column, one that does
    /// not.
    fn wide_inputs(column: usize) -> Vec<String> {
        WIDE.iter()
            .flat_map(|w| [(*w).to_owned(), w.repeat(column)])
            .collect()
    }

    fn event(account: &str, outcome: PollOutcome) -> PollEvent {
        PollEvent {
            id: PollId::zero(),
            ts: now(),
            provider: "claude".to_owned(),
            account: AccountId::from(account),
            trigger: PollTrigger::Scheduled,
            outcome,
            latency_ms: 42,
        }
    }

    /// A 5-hour window the provider says resets in 2½ hours, which the daemon
    /// saw restart half an hour ago inside a ten-minute bracket.
    ///
    /// The two answers about where it began are far apart on purpose: the
    /// provider's arithmetic gives `now - 2h30m`, the daemon's evidence gives
    /// `now - 30m`, and a rule drawn at the first while the footer reads the
    /// second is the disagreement this fixture exists to catch.
    fn anchored_view() -> WindowView {
        WindowView {
            window: QuotaWindow {
                id: WindowId::from("session_5h"),
                label: "Session — 5 hour".into(),
                scope: WindowScope::AccountWide,
                reset_kind: ResetKind::Rolling(std::time::Duration::from_secs(5 * 3600)),
                unit: QuotaUnit::Percent,
                used: 40.0,
                limit: Some(100.0),
                reset_at: Some(now() + chrono::Duration::minutes(150)),
            },
            hint: RenderHint {
                style: BarStyle::Percent,
                warn_threshold: 0.8,
                critical_threshold: 0.95,
                note: None,
            },
            observed_start: Some(ObservedStart {
                not_before: now() - chrono::Duration::minutes(35),
                not_after: now() - chrono::Duration::minutes(25),
            }),
        }
    }

    #[test]
    fn details_rows_are_counted_by_word_as_they_wrap() {
        assert_eq!(wrapped_rows("", 10), 1);
        assert_eq!(wrapped_rows("abc def", 10), 1);
        // Fits a row exactly, then one word over.
        assert_eq!(wrapped_rows("aaaa bbbb cccc", 9), 2);
        assert_eq!(
            wrapped_rows("aaaaaa bbbbbb cccccc", 10),
            3,
            "20 cells, 3 rows"
        );
        // A word longer than the width breaks across rows.
        assert_eq!(wrapped_rows("aaaaaaaaaaaaaaaaaaaaaaaaa", 10), 3);
        assert_eq!(wrapped_rows("x aaaaaaaaaaaaaaaaaaaa", 10), 3);
    }

    #[test]
    fn a_panned_chart_rules_off_the_window_that_is_actually_running() {
        // Panned back an hour on a six-hour range, so the drawn interval ends
        // before the restart the daemon observed.
        let until = now() - chrono::Duration::hours(1);
        let from = until - chrono::Duration::hours(6);

        let live: Vec<_> = trend_rules(Some(&anchored_view()), &[], from, until, now())
            .into_iter()
            .filter(|b| b.kind == BoundaryKind::CurrentStart)
            .collect();
        // The window began at `now - 30m`, to the right of everything drawn,
        // so the honest answer is no rule at all — not a rule elsewhere.
        assert!(live.is_empty(), "expected no live-start rule, got {live:?}");

        // Resolving against the panned edge instead of `now` is what would put
        // one there. The anchor fails `not_after <= until` and the start falls
        // back to `reset_at - span`, an instant two hours inside the *previous*
        // window instance — and squarely within the drawn interval, so it draws
        // a rule, while the footer beside it still reads `now - 30m`.
        let dropped = metrics::effective_window(&anchored_view(), until).expect("a reset instant");
        assert_eq!(dropped.start, now() - chrono::Duration::minutes(150));
        assert!(
            dropped.start >= from && dropped.start <= until,
            "the fallback start is inside the drawn interval, which is why it draws"
        );
        let kept = metrics::effective_window(&anchored_view(), now()).expect("a reset instant");
        assert_eq!(kept.start, now() - chrono::Duration::minutes(30));
    }

    /// A 24h chart ending at `now`, mapped the way `render_trend` maps it.
    const DAY: f64 = 24.0 * 3600.0;

    fn x_of(ts: DateTime<Utc>) -> f64 {
        DAY - (now() - ts).num_seconds() as f64
    }

    fn upcoming(hours: i64) -> Vec<Boundary> {
        vec![Boundary {
            at: now() + chrono::Duration::hours(hours),
            kind: BoundaryKind::UpcomingReset,
        }]
    }

    #[test]
    fn the_axis_grows_just_far_enough_to_hold_a_near_reset() {
        // 2h out of a 24h range is inside the 20% ceiling.
        let lead = future_lead(&upcoming(2), DAY, x_of, true);
        assert_eq!(lead, 2.0 * 3600.0);
        assert!(lead <= DAY * FUTURE_LEAD_MAX);
    }

    #[test]
    fn a_distant_reset_is_dropped_rather_than_squashing_the_history() {
        // A weekly window on a 24h chart: 3 days out is far past the ceiling.
        assert_eq!(future_lead(&upcoming(72), DAY, x_of, true), 0.0);
        // And exactly at the ceiling it still fits.
        assert!(future_lead(&upcoming(4), DAY, x_of, true) > 0.0);
    }

    #[test]
    fn a_panned_chart_never_grows() {
        assert_eq!(future_lead(&upcoming(2), DAY, x_of, false), 0.0);
    }

    #[test]
    fn without_an_upcoming_reset_there_is_nothing_to_make_room_for() {
        let past = vec![Boundary {
            at: now() - chrono::Duration::hours(3),
            kind: BoundaryKind::CurrentStart,
        }];
        assert_eq!(future_lead(&past, DAY, x_of, true), 0.0);
        assert_eq!(future_lead(&[], DAY, x_of, true), 0.0);
    }

    #[test]
    fn a_rule_is_vertical_and_spans_the_plot() {
        let points = vrule(42.0, 100.0);
        assert!(points.iter().all(|(x, _)| *x == 42.0));
        assert_eq!(points.first().unwrap().1, 0.0);
        assert_eq!(points.last().unwrap().1, 100.0);
        // Dense enough that no plot row is left with a gap in the rule.
        assert!(points.len() > 16);
    }

    #[test]
    fn each_boundary_reads_at_its_own_volume() {
        // Scheduled rollovers recede; the live window matches its series;
        // anything unadvertised is flagged.
        assert_eq!(rule_color(BoundaryKind::Rollover), theme::BOUNDARY);
        assert_eq!(rule_color(BoundaryKind::Surprise), theme::BOUNDARY_SURPRISE);
        assert_eq!(rule_color(BoundaryKind::CurrentStart), theme::BOUNDARY_LIVE);
        assert_eq!(
            rule_color(BoundaryKind::UpcomingReset),
            theme::BOUNDARY_LIVE
        );
        assert_ne!(rule_color(BoundaryKind::Rollover), theme::BOUNDARY_SURPRISE);
    }

    #[test]
    fn axis_labels_run_backwards_to_the_left_and_forwards_past_the_present() {
        let left = now() - chrono::Duration::hours(24);
        // Extended by 2h to reach an upcoming reset.
        let labels = x_labels(left, DAY + 2.0 * 3600.0, now());
        let text: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        assert!(text[0].starts_with('-'), "{text:?}");
        assert!(text[2].starts_with('+'), "{text:?}");

        // Unextended, the right edge is the present itself.
        let plain = x_labels(left, DAY, now());
        assert_eq!(plain[2].to_string(), "now");
        // Including when the frame is drawn a moment after the fetch.
        let late = x_labels(left, DAY, now() + chrono::Duration::seconds(2));
        assert_eq!(late[2].to_string(), "now");
    }

    /// The activity account column is exactly its budget whatever the account
    /// id is made of.
    ///
    /// Asserted against `activity_line` rather than against the helpers it
    /// composes, for the same reason `the_label_column_holds_its_width_for_any_label`
    /// is: proving `pad_to_cells` and `truncate` separately leaves the call
    /// site free to pair a cell-truncated string with a char-padding
    /// `format!("{:<22}", ..)`, and no test in the crate notices.
    #[test]
    fn the_activity_account_column_holds_its_width_for_any_account() {
        const COLUMN: usize = 22;
        for account in wide_inputs(COLUMN) {
            let event = event(&account, PollOutcome::Success { windows: vec![] });
            let line = activity_line(&event, account.clone(), now());
            // The span carries the two-space gutter ahead of the column.
            let drawn = cells(&line.spans[2].content);
            assert_eq!(
                drawn,
                COLUMN + 2,
                "account {account:?} drew {drawn} cells in a {COLUMN}-cell column"
            );
        }
    }

    /// The outcome column too — and this one carries provider-controlled text
    /// verbatim, so it is the field an untrusted string reaches first.
    #[test]
    fn the_activity_outcome_column_holds_its_width_for_any_error() {
        const COLUMN: usize = 40;
        for message in wide_inputs(COLUMN) {
            for outcome in [
                PollOutcome::SchemaDrift(message.clone()),
                PollOutcome::NetworkError(message.clone()),
            ] {
                let line = activity_line(&event("acct", outcome), "acct".into(), now());
                let drawn = cells(&line.spans[3].content);
                assert_eq!(
                    drawn, COLUMN,
                    "error {message:?} drew {drawn} cells in a {COLUMN}-cell column"
                );
            }
        }
    }

    fn provider(discovery_error: Option<&str>) -> ProviderHealth {
        ProviderHealth {
            provider: "claude".to_owned(),
            accounts: Vec::new(),
            consecutive_failures: 0,
            last_error: None,
            discovery_error: discovery_error.map(str::to_owned),
        }
    }

    /// A provider whose discovery failed has no failing polls to count, so
    /// the discovery error alone has to mark it failed and say why.
    #[test]
    fn a_failed_discovery_marks_the_provider_failed_and_names_the_error() {
        let line = provider_line(&provider(Some("no Claude Code login found")));
        assert_eq!(line.spans[0].content, " ▲ ");
        assert_eq!(line.spans[0].style.fg, Some(theme::CRIT));
        let last = line.spans.last().expect("spans");
        assert_eq!(
            last.content,
            "  discovery failed: no Claude Code login found"
        );
        assert_eq!(last.style.fg, Some(theme::CRIT));
    }

    /// Falsifier for the test above: without a discovery error the same
    /// provider is healthy and carries no failure text.
    #[test]
    fn a_provider_without_a_discovery_error_is_healthy() {
        let line = provider_line(&provider(None));
        assert_eq!(line.spans[0].content, " ● ");
        assert_eq!(line.spans[0].style.fg, Some(theme::OK));
        assert!(line
            .spans
            .iter()
            .all(|span| !span.content.contains("discovery failed")));
    }

    /// And the Health tab's account column, which is the same pairing at a
    /// different width.
    #[test]
    fn the_health_account_column_holds_its_width_for_any_account() {
        const COLUMN: usize = 24;
        for account in wide_inputs(COLUMN) {
            let health = ProviderHealth {
                provider: "claude".to_owned(),
                accounts: vec![AccountHealth {
                    account: AccountId::from(account.as_str()),
                    consecutive_failures: 0,
                    last_error: None,
                    last_poll_ts: Some(now()),
                    schedule: teiryo_core::PollSchedule::Polling {
                        interval_secs: 300,
                        next_poll_at: None,
                    },
                }],
                consecutive_failures: 0,
                last_error: None,
                discovery_error: None,
            };
            let lines = account_lines(&health, ToString::to_string, now());
            // Gutter again: five cells of indent, the ok/fail flag, then the
            // column behind two spaces.
            let drawn = cells(&lines[0].spans[2].content);
            assert_eq!(
                drawn,
                COLUMN + 2,
                "account {account:?} drew {drawn} cells in a {COLUMN}-cell column"
            );
        }
    }
}
