use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::MCP_URL_REVEAL_DURATION;
use crate::usage_pricing;

pub(crate) const MCP_URL_REVEAL_BAR_CELLS: usize = 10;
pub(crate) const PRICE_DISPLAY_DECIMALS: usize = 6;

pub(crate) fn terminal_cell_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Word-wrap styled spans to `width` cells, keeping every character and its
/// style. Words are separated by spaces (a run of spaces becomes one); a word
/// wider than the width is split by cells rather than cut off.
pub(crate) fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Line<'static>> {
    type Styled = Vec<(char, Style)>;
    if width == 0 {
        return Vec::new();
    }
    let mut words: Vec<Styled> = vec![Vec::new()];
    for span in spans {
        for ch in span.content.chars() {
            if ch == ' ' {
                if words.last().is_some_and(|word| !word.is_empty()) {
                    words.push(Vec::new());
                }
            } else if let Some(word) = words.last_mut() {
                word.push((ch, span.style));
            }
        }
    }
    let cells = |text: &[(char, Style)]| -> usize {
        text.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum()
    };
    let mut lines: Vec<Styled> = Vec::new();
    let mut current: Styled = Vec::new();
    for word in words.into_iter().filter(|word| !word.is_empty()) {
        if !current.is_empty() && cells(&current) + 1 + cells(&word) <= width {
            current.push((' ', Style::default()));
            current.extend(word);
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        for (ch, style) in word {
            if cells(&current) + ch.width().unwrap_or(0) > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            current.push((ch, style));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
        .into_iter()
        .map(|line| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut run = String::new();
            let mut run_style = Style::default();
            for (ch, style) in line {
                if !run.is_empty() && style != run_style {
                    spans.push(Span::styled(std::mem::take(&mut run), run_style));
                }
                run_style = style;
                run.push(ch);
            }
            if !run.is_empty() {
                spans.push(Span::styled(run, run_style));
            }
            Line::from(spans)
        })
        .collect()
}

pub(crate) fn pad_right_to_cell_width(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(terminal_cell_width(text)))
    )
}

pub(crate) fn trim_line(text: &str, max_cells: usize) -> String {
    if terminal_cell_width(text) <= max_cells {
        return text.to_string();
    }
    if max_cells <= 3 {
        return ".".repeat(max_cells);
    }

    let target_width = max_cells - 3;
    let mut kept = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if width.saturating_add(ch_width) > target_width {
            break;
        }
        kept.push(ch);
        width = width.saturating_add(ch_width);
    }
    format!("{kept}...")
}

pub(crate) fn format_session_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    if total_seconds < 60 {
        return format!("{total_seconds}s");
    }

    let minutes = total_seconds / 60;
    if minutes < 60 {
        return format!("{}m {}s", minutes, total_seconds % 60);
    }

    format!("{}h {}m", minutes / 60, minutes % 60)
}

pub(crate) fn format_token_compact(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }

    let (unit, suffix) = if value >= 1_000_000_000 {
        (1_000_000_000.0, "B")
    } else if value >= 1_000_000 {
        (1_000_000.0, "M")
    } else {
        (1_000.0, "K")
    };
    let scaled = value as f64 / unit;
    let decimals = if scaled >= 100.0 { 0 } else { 1 };
    let formatted = format!("{scaled:.prec$}", prec = decimals);
    format!("{}{}", formatted.trim_end_matches(".0"), suffix)
}

/// Renders usage cost with an explicit unpriced tail: `$X` when every bucket is
/// priced, `$X+N/A` when some buckets have no registry entry, `N/A` when nothing
/// could be priced (or the estimate is not a finite number), and `$0` when no
/// usage was recorded at all. Chosen over a bare `$X*` marker because the status
/// panel has no legend line to explain it; no inner space keeps it one table cell.
pub(crate) fn format_cost_estimate_usd(estimate: usage_pricing::CostEstimate) -> String {
    if !estimate.priced_usd.is_finite() {
        "N/A".to_string()
    } else if estimate.priced_usd > 0.0 {
        if estimate.unpriced_tokens == 0 {
            format!("${}", format_usd_short(estimate.priced_usd))
        } else {
            format!("${}+N/A", format_usd_short(estimate.priced_usd))
        }
    } else if estimate.is_unpriced() {
        "N/A".to_string()
    } else {
        "$0".to_string()
    }
}

/// Average cost per call or per day, priced over `count` units of the matching
/// metric. Averages only cover the priced part; the unpriced tail (if any) keeps
/// the `+N/A` marker so a partially priced map never reads as fully billed.
pub(crate) fn format_average_usage_cost_usd(
    estimate: usage_pricing::CostEstimate,
    count: u64,
) -> String {
    if count == 0 {
        return "$0".to_string();
    }
    format_cost_estimate_usd(usage_pricing::CostEstimate {
        priced_usd: estimate.priced_usd / count as f64,
        unpriced_tokens: u64::from(estimate.unpriced_tokens > 0),
    })
}

pub(crate) fn format_usd_compact(usd: f64) -> String {
    let formatted = format!("{usd:.prec$}", prec = PRICE_DISPLAY_DECIMALS);
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Dashboard-sized dollars: whole dollars from $100, cents from $1, and three
/// significant digits below that, so sub-cent rates stay visible (`0.00042`)
/// without the six-decimal tail of [`format_usd_compact`]. A non-finite input
/// renders `N/A` so a broken rate never reads as a free one.
pub(crate) fn format_usd_short(usd: f64) -> String {
    if !usd.is_finite() {
        return "N/A".to_string();
    }
    if usd <= 0.0 {
        return "0".to_string();
    }
    let decimals = if usd >= 100.0 {
        0
    } else if usd >= 1.0 {
        2
    } else {
        ((-usd.log10()).floor() as usize + 3).min(PRICE_DISPLAY_DECIMALS)
    };
    let formatted = format!("{usd:.decimals$}");
    if decimals == 0 {
        return formatted;
    }
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn mcp_url_reveal_seconds(remaining: Duration) -> u64 {
    remaining
        .as_millis()
        .div_ceil(1_000)
        .min(MCP_URL_REVEAL_DURATION.as_secs() as u128) as u64
}

pub(crate) fn mcp_url_reveal_bar_segments(remaining: Duration) -> (String, String) {
    let total_millis = MCP_URL_REVEAL_DURATION.as_millis();
    let remaining_millis = remaining.as_millis().min(total_millis);
    let lit = remaining_millis
        .saturating_mul(MCP_URL_REVEAL_BAR_CELLS as u128)
        .div_ceil(total_millis) as usize;
    (
        "━".repeat(lit.min(MCP_URL_REVEAL_BAR_CELLS)),
        "─".repeat(MCP_URL_REVEAL_BAR_CELLS.saturating_sub(lit)),
    )
}

pub(crate) fn session_cost_rates(cost_usd: f64, elapsed: Duration) -> (f64, f64) {
    let elapsed_secs = elapsed.as_secs_f64();
    if elapsed_secs <= 0.0 {
        return (0.0, 0.0);
    }
    let cost_per_min_usd = cost_usd * 60.0 / elapsed_secs;
    (cost_per_min_usd, cost_per_min_usd * 60.0)
}

#[cfg(test)]
mod wrap_tests {
    use super::wrap_spans;
    use ratatui::style::{Color, Style};
    use ratatui::text::Span;

    fn plain(lines: &[ratatui::text::Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn wraps_at_word_boundaries_and_keeps_styles() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let spans = vec![
            Span::styled("↓REQ", red),
            Span::raw(" "),
            Span::styled("1.2K", blue),
            Span::raw(" "),
            Span::styled("$", red),
            Span::styled("0.05", blue),
        ];
        let lines = wrap_spans(&spans, 9);
        assert_eq!(plain(&lines), ["↓REQ 1.2K", "$0.05"]);
        assert_eq!(lines[0].spans[0].style, red);
        assert_eq!(lines[0].spans[2].style, blue);
        // "$" and the price stay together; each keeps its own style.
        assert_eq!(lines[1].spans[0].style, red);
        assert_eq!(lines[1].spans[1].style, blue);
    }

    #[test]
    fn splits_a_word_wider_than_the_width_without_dropping_text() {
        let lines = wrap_spans(&[Span::raw("abcdefghij")], 4);
        assert_eq!(plain(&lines), ["abcd", "efgh", "ij"]);
        // Wide glyphs count two cells and are never cut in half.
        let lines = wrap_spans(&[Span::raw("你的電腦好")], 5);
        assert_eq!(plain(&lines), ["你的", "電腦", "好"]);
        assert!(wrap_spans(&[Span::raw("x")], 0).is_empty());
    }
}
