//! Draws the charts of extensions and scripts: ratatui those with axes, and the ones with
//! a row for each series here, as its own have no names beside the bars.

use odla_core::dialog::width as columns;
use odla_core::view::{Chart, ChartKind, Series, Style as Named, number};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Chart as Axes, Dataset, GraphType, Widget};

use super::text::clean;
use super::{cut, dim};

/// Of the series, in their order.
const COLORS: [Color; 6] = [Color::Cyan, Color::Yellow, Color::Green, Color::Magenta, Color::Blue, Color::Red];
const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// With less there is no room for axes and something between them.
const LEAST: (usize, usize) = (16, 4);

/// `chart` in `width`, and in `most` rows if it can be made lower.
pub fn lines(chart: &Chart, width: usize, most: usize) -> Vec<Line<'static>> {
    let lines = match chart.kind {
        ChartKind::Bar => rows(chart, width, bar),
        ChartKind::Spark => rows(chart, width, spark),
        ChartKind::Line | ChartKind::Scatter => {
            let mut lines = vec![legend(chart)];
            let height = chart.height.min(most.saturating_sub(1));
            if width >= LEAST.0 && height >= LEAST.1 {
                lines.extend(axes(chart, width, height));
            } else {
                lines = rows(chart, width, spark);
            }
            lines
        }
    };
    lines.into_iter().map(|line| cut(line, width)).collect()
}

fn color(at: usize) -> Style {
    Style::new().fg(COLORS[at % COLORS.len()])
}

/// A break would move all rows below it.
fn name(text: &str) -> String {
    clean(text).replace('\n', " ")
}

fn legend(chart: &Chart) -> Line<'static> {
    let mut spans = Vec::new();
    for (at, series) in chart.series.iter().enumerate() {
        spans.extend([Span::styled("● ", color(at)), Span::raw(name(&series.name)), Span::raw("  ")]);
    }
    let axes: Vec<String> = [("↑", &chart.y), ("→", &chart.x)].iter().filter(|(_, what)| !what.is_empty()).map(|(arrow, what)| format!("{arrow} {}", name(what))).collect();
    spans.push(Span::styled(axes.join("  "), dim()));
    Line::from(spans)
}

fn axes(chart: &Chart, width: usize, height: usize) -> Vec<Line<'static>> {
    let axis = |(low, high): (f64, f64), labels: usize| {
        let range = high - low;
        // All the same: draw it in the middle.
        let (low, high) = if range > 0.0 { (low, high) } else { (low - 1.0, high + 1.0) };
        let step = (high - low) / (labels - 1) as f64;
        let labels = (0..labels).map(|at| number(low + step * at as f64, high - low));
        Axis::default().style(dim()).bounds([low, high]).labels(labels.collect::<Vec<_>>())
    };
    let [x, y] = chart.bounds();
    let (graph, marker) = if chart.kind == ChartKind::Line { (GraphType::Line, Marker::Braille) } else { (GraphType::Scatter, Marker::Dot) };
    let sets = chart.series.iter().enumerate().map(|(at, series)| Dataset::default().graph_type(graph).marker(marker).style(color(at)).data(&series.points));
    let area = Rect::new(0, 0, u16::try_from(width).unwrap_or(u16::MAX).min(500), u16::try_from(height).unwrap_or(u16::MAX).min(100));
    let mut buffer = Buffer::empty(area);
    Axes::new(sets.collect()).x_axis(axis(x, 3)).y_axis(axis(y, if height < 8 { 2 } else { 3 })).render(area, &mut buffer);
    // Only numbers and dots are in it, each in a cell of its own.
    let row = |y| Line::from_iter((0..area.width).map(|x| {
        let cell = &buffer[(x, y)];
        (cell.symbol().to_owned(), Style { fg: Some(cell.fg).filter(|fg| *fg != Color::Reset), ..Style::new() })
    }).fold(Vec::<(String, Style)>::new(), |mut parts, (text, style)| {
        match parts.last_mut() {
            Some((before, same)) if *same == style => before.push_str(&text),
            _ => parts.push((text, style)),
        }
        parts
    }).into_iter().map(|(text, style)| Span::styled(text, style)));
    (0..area.height).map(row).collect()
}

/// A row for each series: its name, what `draw` makes of it in the columns left, and its last value.
fn rows(chart: &Chart, width: usize, draw: fn(&Series, f64, usize) -> String) -> Vec<Line<'static>> {
    let names: Vec<String> = chart.series.iter().map(|series| name(&series.name)).collect();
    let largest = chart.series.iter().filter_map(Series::last).fold(0.0, |most: f64, value| most.max(value.abs()));
    let values: Vec<String> = chart.series.iter().map(|series| series.last().map_or_else(String::new, |value| number(value, value))).collect();
    // Half the width at most for names, so a long one is not cut while there is
    // still room for a bar.
    let before = names.iter().map(|name| columns(name)).max().unwrap_or(0).min(width / 2);
    let after = values.iter().map(String::len).max().unwrap_or(0);
    let room = width.saturating_sub(before + after + 2);
    chart.series.iter().zip(names).zip(values).enumerate().map(|(at, ((series, name), value))| {
        let mut line = cut(Line::raw(name), before);
        let gap = before - line.width().min(before) + 1;
        let below = chart.kind == ChartKind::Bar && series.last().is_some_and(|value| value < 0.0);
        let style = if below { Style::new().fg(super::view::color(Named::BAD.color).unwrap_or_default()) } else { color(if chart.kind == ChartKind::Bar { 0 } else { at }) };
        line.push_span(Span::raw(" ".repeat(gap)));
        line.push_span(Span::styled(draw(series, largest, room), style));
        line.push_span(Span::raw(format!(" {value}")));
        line
    }).collect()
}

fn bar(series: &Series, largest: f64, room: usize) -> String {
    let part = series.last().map_or(0.0, |value| if largest > 0.0 { value.abs() / largest } else { 0.0 });
    let eighths = (part * (room * 8) as f64).round() as usize;
    format!("{}{}", "█".repeat(eighths / 8), EIGHTHS[eighths % 8])
}

/// The mean of the values that share a column.
fn spark(series: &Series, _: f64, room: usize) -> String {
    let values: Vec<f64> = series.points.iter().map(|point| point.1).collect();
    if values.is_empty() || room == 0 {
        return String::new();
    }
    let means: Vec<f64> = values.chunks(values.len().div_ceil(room)).map(|part| part.iter().sum::<f64>() / part.len() as f64).collect();
    let (low, high) = means.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| (low.min(*value), high.max(*value)));
    means.iter().map(|value| if high > low { LEVELS[((value - low) / (high - low) * 7.0).round() as usize] } else { LEVELS[3] }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart(kind: ChartKind, series: &[(&str, &[f64])]) -> Chart {
        let series = series.iter().map(|(name, values)| Series::new(*name, values.iter().zip(1..).map(|(y, x)| (f64::from(x), *y)).collect()));
        Chart::new(kind, series.collect()).unwrap()
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.to_string().trim_end().to_owned()).collect()
    }

    #[test]
    fn bars_are_as_long_as_their_values() {
        let bars = chart(ChartKind::Bar, &[("core", &[8.0]), ("c\x1b[2Jli", &[1.0]), ("less", &[-4.0])]);
        assert_eq!(text(&lines(&bars, 16, 99)), ["core ████████ 8", "cli  █ 1", "less ████ -4"]);
    }

    #[test]
    fn a_long_name_is_not_cut_while_there_is_room() {
        let bars = chart(ChartKind::Bar, &[("a long series name", &[8.0])]);
        assert_eq!(text(&lines(&bars, 40, 99)), [format!("a long series name {} 8", "█".repeat(19))]);
    }

    #[test]
    fn sparks_fit_their_columns() {
        let sparks = chart(ChartKind::Spark, &[("a", &[0.0, 7.0]), ("b", &[5.0; 100])]);
        assert_eq!(text(&lines(&sparks, 14, 99)), ["a ▁█ 7", "b ▄▄▄▄▄▄▄▄▄▄ 5"]);
    }

    #[test]
    fn a_line_has_axes_in_the_room_there_is() {
        let line = Chart { y: "MB".into(), ..chart(ChartKind::Line, &[("one", &[1.0, 5.0, 3.0]), ("two", &[2.0, 2.0, 2.0])]) };
        let shown = lines(&line, 40, 99);
        assert_eq!(shown.len(), 13);
        assert!(shown.iter().all(|line| line.width() <= 40));
        let shown = text(&shown);
        assert_eq!(shown[0], "● one  ● two  ↑ MB");
        assert!(shown[1].contains('5') && shown[11].contains('└') && shown[12].ends_with('3'), "{shown:#?}");
        assert!(shown.concat().chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)));
        assert_eq!(lines(&line, 40, 8).len(), 8);
        // Too small for axes.
        assert_eq!(lines(&line, 40, 3).len(), 2);
        assert_eq!(lines(&line, 10, 99).len(), 2);
        for width in 1..40 {
            assert!(lines(&line, width, 9).iter().all(|line| line.width() <= width), "{width}");
        }
        // One value, or all the same.
        assert_eq!(lines(&chart(ChartKind::Scatter, &[("a", &[3.0])]), 40, 99).len(), 13);
    }
}
