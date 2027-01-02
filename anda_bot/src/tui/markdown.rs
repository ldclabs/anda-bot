use std::collections::HashSet;

use ::markdown::{
    ParseOptions,
    mdast::{AlignKind, Node},
    unist::Position,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use crate::engine::{PromptTokenKind, scan_prompt_tokens};

use super::{
    text::{display_width, normalize_newlines},
    theme,
};

const TUI_EXTRA_COMMANDS: &[&str] = &["memory", "brain", "reload", "batch"];

#[derive(Clone, Copy)]
struct StyleRange {
    start: usize,
    end: usize,
    priority: u8,
    style: Style,
}

struct TableReplacement {
    start: usize,
    end: usize,
    lines: Vec<Line<'static>>,
}

struct LineBuilder {
    lines: Vec<Line<'static>>,
    current: Line<'static>,
}

impl LineBuilder {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            current: Line::from(Vec::<Span<'static>>::new()),
        }
    }

    fn push_text(&mut self, text: &str, start_offset: usize, ranges: &[StyleRange]) {
        let mut local_start = 0;
        for line in text.split_inclusive('\n') {
            let has_newline = line.ends_with('\n');
            let line_text = if has_newline {
                &line[..line.len() - 1]
            } else {
                line
            };

            self.push_line_text(line_text, start_offset + local_start, ranges);
            local_start += line_text.len();

            if has_newline {
                self.finish_line();
                local_start += 1;
            }
        }
    }

    fn push_rendered_lines(&mut self, lines: Vec<Line<'static>>) {
        let mut lines = lines.into_iter();
        let Some(first) = lines.next() else {
            return;
        };

        if self.current.spans.is_empty() {
            self.current = first;
        } else {
            self.finish_line();
            self.current = first;
        }

        for line in lines {
            self.finish_line();
            self.current = line;
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.finish_line();
        self.lines
    }

    fn finish_line(&mut self) {
        let current = std::mem::replace(&mut self.current, Line::from(Vec::<Span<'static>>::new()));
        self.lines.push(current);
    }

    fn push_line_text(&mut self, text: &str, start_offset: usize, ranges: &[StyleRange]) {
        let end_offset = start_offset + text.len();
        let mut current_offset = start_offset;

        while current_offset < end_offset {
            let style = style_at(current_offset, ranges);
            let next_offset = next_style_boundary(current_offset, end_offset, ranges);
            let start = current_offset - start_offset;
            let end = next_offset - start_offset;
            push_span(&mut self.current, &text[start..end], style);
            current_offset = next_offset;
        }
    }
}

pub(super) fn prompt_token_ranges(
    text: &str,
    known_skills: Option<&HashSet<String>>,
) -> Vec<(usize, usize, Style)> {
    scan_prompt_tokens(text, TUI_EXTRA_COMMANDS)
        .into_iter()
        .filter_map(|token| match token.kind {
            PromptTokenKind::Command => {
                Some((token.start, token.end, theme::prompt_command_style()))
            }
            PromptTokenKind::Skill => {
                let matched = match known_skills {
                    Some(skills) => skills.contains(&token.name),
                    // Before the daemon's active skill list loads, only highlight
                    // skill-shaped names containing a lowercase letter so `$HOME`
                    // or `$100` never flash as skills.
                    None => token.name.bytes().any(|b| b.is_ascii_lowercase()),
                };
                matched.then_some((token.start, token.end, theme::prompt_skill_style()))
            }
        })
        .collect()
}

pub(super) fn render(text: &str) -> Vec<Line<'static>> {
    render_inner(text, false, None)
}

pub(super) fn render_user(
    text: &str,
    known_skills: Option<&HashSet<String>>,
) -> Vec<Line<'static>> {
    render_inner(text, true, known_skills)
}

fn render_inner(
    text: &str,
    highlight_prompts: bool,
    known_skills: Option<&HashSet<String>>,
) -> Vec<Line<'static>> {
    let text = normalize_newlines(text);
    let tree = match ::markdown::to_mdast(&text, &ParseOptions::gfm()) {
        Ok(tree) => tree,
        Err(err) => {
            log::warn!("Markdown parse failed in TUI transcript: {err}");
            return plain_text_lines(&text);
        }
    };

    let mut ranges = Vec::new();
    let mut tables = Vec::new();
    let mut protected = Vec::new();
    collect_node_metadata(
        &tree,
        &text,
        highlight_prompts,
        &mut ranges,
        &mut tables,
        &mut protected,
    );
    if highlight_prompts {
        for (start, end, style) in prompt_token_ranges(&text, known_skills) {
            let overlaps_protected = protected
                .iter()
                .any(|&(p_start, p_end)| start < p_end && end > p_start);
            if !overlaps_protected {
                ranges.push(StyleRange {
                    start,
                    end,
                    priority: 50,
                    style,
                });
            }
        }
    }
    ranges.sort_by_key(|range| (range.priority, range.start, range.end));
    tables.sort_by_key(|table| table.start);

    let mut builder = LineBuilder::new();
    let mut cursor = 0;
    for table in tables {
        if table.start < cursor || table.end > text.len() {
            continue;
        }

        builder.push_text(&text[cursor..table.start], cursor, &ranges);
        builder.push_rendered_lines(table.lines);
        cursor = table.end;
    }
    builder.push_text(&text[cursor..], cursor, &ranges);

    builder.finish()
}

fn collect_node_metadata(
    node: &Node,
    text: &str,
    highlight_prompts: bool,
    ranges: &mut Vec<StyleRange>,
    tables: &mut Vec<TableReplacement>,
    protected: &mut Vec<(usize, usize)>,
) {
    if let Node::Table(table) = node {
        if let Some(position) = node.position()
            && let Some(lines) = render_table(table, text, position)
        {
            tables.push(TableReplacement {
                start: position.start.offset,
                end: position.end.offset,
                lines,
            });
        }
        return;
    }

    let is_protected = matches!(
        node,
        Node::Code(_)
            | Node::Math(_)
            | Node::InlineCode(_)
            | Node::InlineMath(_)
            | Node::Link(_)
            | Node::LinkReference(_)
            | Node::Image(_)
            | Node::ImageReference(_)
    );
    if is_protected && let Some(position) = node.position() {
        protected.push((position.start.offset, position.end.offset));
    }

    let styled = match node {
        Node::Heading(h) => Some((heading_style(h.depth), 10)),
        Node::Blockquote(_) => Some((
            if highlight_prompts {
                theme::prompt_quote_style()
            } else {
                blockquote_style()
            },
            10,
        )),
        Node::List(_) => Some((list_style(), 10)),
        Node::Code(_)
        | Node::Math(_)
        | Node::Yaml(_)
        | Node::Toml(_)
        | Node::Html(_)
        | Node::MdxjsEsm(_)
        | Node::MdxFlowExpression(_) => Some((code_block_style(), 10)),
        Node::ThematicBreak(_) | Node::Definition(_) => Some((theme::dim_style(), 10)),
        Node::Emphasis(_) => Some((emphasis_style(), 30)),
        Node::Strong(_) => Some((strong_style(), 31)),
        Node::Delete(_) => Some((delete_style(), 30)),
        Node::InlineCode(_) | Node::InlineMath(_) => Some((inline_code_style(), 40)),
        Node::Link(_)
        | Node::LinkReference(_)
        | Node::Image(_)
        | Node::ImageReference(_)
        | Node::FootnoteReference(_) => Some((link_style(), 40)),
        _ => None,
    };
    if let Some((style, priority)) = styled {
        push_node_style(node, ranges, style, priority);
    }
    if let Some(children) = node.children() {
        for child in children {
            collect_node_metadata(child, text, highlight_prompts, ranges, tables, protected);
        }
    }
}

fn push_node_style(node: &Node, ranges: &mut Vec<StyleRange>, style: Style, priority: u8) {
    if let Some(position) = node.position() {
        push_style_range(ranges, position, style, priority);
    }
}

fn push_style_range(ranges: &mut Vec<StyleRange>, position: &Position, style: Style, priority: u8) {
    if position.start.offset < position.end.offset {
        ranges.push(StyleRange {
            start: position.start.offset,
            end: position.end.offset,
            priority,
            style,
        });
    }
}

fn style_at(offset: usize, ranges: &[StyleRange]) -> Style {
    ranges
        .iter()
        .filter(|range| range.start <= offset && offset < range.end)
        .fold(Style::default(), |style, range| style.patch(range.style))
}

fn next_style_boundary(offset: usize, end: usize, ranges: &[StyleRange]) -> usize {
    ranges
        .iter()
        .filter_map(|range| {
            if range.start > offset && range.start < end {
                Some(range.start)
            } else if range.end > offset && range.end < end {
                Some(range.end)
            } else {
                None
            }
        })
        .min()
        .unwrap_or(end)
}

fn render_table(
    table: &::markdown::mdast::Table,
    text: &str,
    position: &Position,
) -> Option<Vec<Line<'static>>> {
    let rows = table_source_rows(text, position).unwrap_or_else(|| table_ast_rows(table));

    if rows.is_empty() {
        return None;
    }

    let column_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths = table_column_widths(&rows, &table.align, column_count);
    let mut lines = Vec::with_capacity(rows.len() + 1);

    for (idx, row) in rows.iter().enumerate() {
        let style = if idx == 0 {
            table_header_style()
        } else {
            table_body_style()
        };
        lines.push(line_from_text(
            &render_table_row(row, &widths, &table.align),
            style,
        ));

        if idx == 0 {
            lines.push(line_from_text(
                &render_table_separator(&widths, &table.align),
                table_separator_style(),
            ));
        }
    }

    Some(lines)
}

fn table_source_rows(text: &str, position: &Position) -> Option<Vec<Vec<String>>> {
    let source = text.get(position.start.offset..position.end.offset)?;
    let mut lines = source.lines();
    let header = split_table_row(lines.next()?)?;
    lines.next()?;

    let mut rows = vec![header];
    rows.extend(lines.filter_map(split_table_row));
    Some(rows)
}

fn table_ast_rows(table: &::markdown::mdast::Table) -> Vec<Vec<String>> {
    table
        .children
        .iter()
        .filter_map(|row| match row {
            Node::TableRow(row) => Some(
                row.children
                    .iter()
                    .map(|cell| normalize_table_cell_text(&cell.to_string()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .collect()
}

fn split_table_row(line: &str) -> Option<Vec<String>> {
    let mut row = line.trim();
    row = row.strip_prefix('|').unwrap_or(row);
    row = row.strip_suffix('|').unwrap_or(row);

    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;

    for ch in row.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        if ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }

        if ch == '|' {
            cells.push(normalize_table_cell_text(&current));
            current.clear();
        } else {
            current.push(ch);
        }
    }

    cells.push(normalize_table_cell_text(&current));

    if cells.is_empty() { None } else { Some(cells) }
}

fn normalize_table_cell_text(text: &str) -> String {
    text.trim().replace('\n', " ")
}

fn table_column_widths(
    rows: &[Vec<String>],
    alignments: &[AlignKind],
    column_count: usize,
) -> Vec<usize> {
    (0..column_count)
        .map(|idx| {
            let cell_width = rows
                .iter()
                .filter_map(|row| row.get(idx))
                .map(|cell| display_width(cell))
                .max()
                .unwrap_or(0);
            cell_width.max(separator_min_width(
                alignments.get(idx).copied().unwrap_or(AlignKind::None),
            ))
        })
        .collect()
}

fn separator_min_width(align: AlignKind) -> usize {
    match align {
        AlignKind::Center => 5,
        AlignKind::Left | AlignKind::Right => 4,
        AlignKind::None => 3,
    }
}

fn render_table_row(row: &[String], widths: &[usize], alignments: &[AlignKind]) -> String {
    let cells = widths
        .iter()
        .enumerate()
        .map(|(idx, width)| {
            align_cell(
                row.get(idx).map(String::as_str).unwrap_or_default(),
                *width,
                alignments.get(idx).copied().unwrap_or(AlignKind::None),
            )
        })
        .collect::<Vec<_>>();
    format!("| {} |", cells.join(" | "))
}

fn render_table_separator(widths: &[usize], alignments: &[AlignKind]) -> String {
    let cells = widths
        .iter()
        .enumerate()
        .map(|(idx, width)| {
            separator_cell(
                *width,
                alignments.get(idx).copied().unwrap_or(AlignKind::None),
            )
        })
        .collect::<Vec<_>>();
    format!("| {} |", cells.join(" | "))
}

fn align_cell(text: &str, width: usize, align: AlignKind) -> String {
    let padding = width.saturating_sub(display_width(text));
    match align {
        AlignKind::Right => format!("{}{}", " ".repeat(padding), text),
        AlignKind::Center => {
            let left = padding / 2;
            let right = padding - left;
            format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
        }
        AlignKind::Left | AlignKind::None => format!("{}{}", text, " ".repeat(padding)),
    }
}

fn separator_cell(width: usize, align: AlignKind) -> String {
    let width = width.max(separator_min_width(align));
    match align {
        AlignKind::Left => format!(":{}", "-".repeat(width - 1)),
        AlignKind::Right => format!("{}:", "-".repeat(width - 1)),
        AlignKind::Center => format!(":{}:", "-".repeat(width - 2)),
        AlignKind::None => "-".repeat(width),
    }
}

fn push_span(line: &mut Line<'static>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }

    if let Some(last) = line.spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    line.spans.push(Span::styled(text.to_string(), style));
}

fn plain_text_lines(text: &str) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|line| line_from_text(line, Style::default()))
        .collect()
}

fn line_from_text(text: &str, style: Style) -> Line<'static> {
    Line::from(vec![Span::styled(text.to_string(), style)])
}

fn heading_style(level: u8) -> Style {
    match level {
        1 => Style::default()
            .fg(theme::PANDA_WHITE)
            .add_modifier(Modifier::BOLD),
        2 => Style::default()
            .fg(theme::BAMBOO_LIGHT)
            .add_modifier(Modifier::BOLD),
        3 => Style::default()
            .fg(theme::BAMBOO_GREEN)
            .add_modifier(Modifier::BOLD),
        _ => Style::default()
            .fg(theme::LEAF_MINT)
            .add_modifier(Modifier::BOLD),
    }
}

fn blockquote_style() -> Style {
    Style::default()
        .fg(theme::BAMBOO_DIM)
        .add_modifier(Modifier::ITALIC)
}

fn list_style() -> Style {
    Style::default().fg(theme::BAMBOO_LIGHT)
}

fn code_block_style() -> Style {
    Style::default().fg(theme::ACCENT_TEAL).bg(theme::FOOTER_BG)
}

fn inline_code_style() -> Style {
    Style::default().fg(theme::ACCENT_TEAL).bg(theme::FOOTER_BG)
}

fn link_style() -> Style {
    Style::default()
        .fg(theme::ACCENT_TEAL)
        .add_modifier(Modifier::UNDERLINED)
}

fn emphasis_style() -> Style {
    Style::default().add_modifier(Modifier::ITALIC)
}

fn strong_style() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn delete_style() -> Style {
    Style::default()
        .fg(theme::BAMBOO_DIM)
        .add_modifier(Modifier::CROSSED_OUT)
}

fn table_header_style() -> Style {
    Style::default()
        .fg(theme::LEAF_MINT)
        .add_modifier(Modifier::BOLD)
}

fn table_separator_style() -> Style {
    Style::default().fg(theme::BAMBOO_DIM)
}

fn table_body_style() -> Style {
    Style::default().fg(theme::BAMBOO_LIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn headings_preserve_source_and_add_style() {
        let lines = render("# Title\n\n### Detail");

        assert_eq!(line_text(&lines[0]), "# Title");
        assert_eq!(line_text(&lines[1]), "");
        assert_eq!(line_text(&lines[2]), "### Detail");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::PANDA_WHITE));
    }

    #[test]
    fn inline_markdown_preserves_source_and_adds_styles() {
        let lines = render("Hello **bold** and `code`.");

        assert_eq!(line_text(&lines[0]), "Hello **bold** and `code`.");
        let bold = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("**bold**"))
            .expect("bold span");
        let code = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("`code`"))
            .expect("code span");

        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(code.style.fg, Some(theme::ACCENT_TEAL));
        assert_eq!(code.style.bg, Some(theme::FOOTER_BG));
    }

    #[test]
    fn tables_render_as_aligned_markdown_source() {
        let lines = render("| Name | Count |\n| :--- | ---: |\n| alpha | 2 |\n| beta | 10 |");

        assert_eq!(line_text(&lines[0]), "| Name  | Count |");
        assert_eq!(line_text(&lines[1]), "| :---- | ----: |");
        assert_eq!(line_text(&lines[2]), "| alpha |     2 |");
        assert_eq!(line_text(&lines[3]), "| beta  |    10 |");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(lines[1].spans[0].style.fg, Some(theme::BAMBOO_DIM));
    }

    #[test]
    fn blockquotes_and_lists_use_dim_and_leaf_styles() {
        let lines = render("> quoted wisdom\n\n- first\n- second");

        assert_eq!(line_text(&lines[0]), "> quoted wisdom");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::BAMBOO_DIM));

        let list_line = lines
            .iter()
            .find(|line| line_text(line) == "- first")
            .expect("list line");
        assert_eq!(list_line.spans[0].style.fg, Some(theme::BAMBOO_LIGHT));
    }

    #[test]
    fn code_blocks_and_thematic_breaks_are_styled() {
        let lines = render("```rust\nlet x = 1;\n```\n\n---");

        let code_line = lines
            .iter()
            .find(|line| line_text(line) == "let x = 1;")
            .expect("code body line");
        assert_eq!(code_line.spans[0].style.fg, Some(theme::ACCENT_TEAL));
        assert_eq!(code_line.spans[0].style.bg, Some(theme::FOOTER_BG));

        let break_line = lines
            .iter()
            .find(|line| line_text(line) == "---")
            .expect("thematic break line");
        assert_eq!(break_line.spans[0].style.fg, Some(theme::BAMBOO_DIM));
    }

    #[test]
    fn strikethrough_links_and_images_are_styled() {
        let lines =
            render("~~gone~~ [docs](https://example.com) ![logo](https://example.com/x.png)");

        let strike = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("~~gone~~"))
            .expect("strikethrough span");
        assert!(strike.style.add_modifier.contains(Modifier::CROSSED_OUT));

        let link = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("[docs]"))
            .expect("link span");
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));

        let image = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("![logo]"))
            .expect("image span");
        assert!(image.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn link_references_and_definitions_are_styled() {
        let lines = render("See [docs][ref].\n\n[ref]: https://example.com");

        let link = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("[docs]"))
            .expect("link reference span");
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));

        let definition = lines
            .iter()
            .find(|line| line_text(line).starts_with("[ref]:"))
            .expect("definition line");
        assert_eq!(definition.spans[0].style.fg, Some(theme::BAMBOO_DIM));
    }

    #[test]
    fn emphasis_is_italic() {
        let lines = render("an *emphasized* word");
        let emphasis = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("*emphasized*"))
            .expect("emphasis span");
        assert!(emphasis.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn heading_styles_vary_by_depth() {
        assert_eq!(heading_style(1).fg, Some(theme::PANDA_WHITE));
        assert_eq!(heading_style(2).fg, Some(theme::BAMBOO_LIGHT));
        assert_eq!(heading_style(3).fg, Some(theme::BAMBOO_GREEN));
        assert_eq!(heading_style(4).fg, Some(theme::LEAF_MINT));

        let lines = render("## Second\n\n#### Fourth");
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::BAMBOO_LIGHT));
        assert_eq!(lines[2].spans[0].style.fg, Some(theme::LEAF_MINT));
    }

    #[test]
    fn center_aligned_tables_pad_cells_evenly() {
        // The centered separator forces a minimum column width of 5.
        let lines = render("| Name |\n| :---: |\n| ab |");

        assert_eq!(line_text(&lines[0]), "| Name  |");
        assert_eq!(line_text(&lines[1]), "| :---: |");
        assert_eq!(line_text(&lines[2]), "|  ab   |");
    }

    #[test]
    fn table_cells_support_escaped_pipes() {
        let row = split_table_row(r#"| a \| b | c |"#).expect("row should parse");
        assert_eq!(row, vec![r#"a \| b"#.to_string(), "c".to_string()]);
    }

    #[test]
    fn align_and_separator_cells_cover_all_alignments() {
        assert_eq!(align_cell("ab", 4, AlignKind::Left), "ab  ");
        assert_eq!(align_cell("ab", 4, AlignKind::Right), "  ab");
        assert_eq!(align_cell("ab", 4, AlignKind::Center), " ab ");
        assert_eq!(align_cell("ab", 4, AlignKind::None), "ab  ");

        assert_eq!(separator_cell(4, AlignKind::Left), ":---");
        assert_eq!(separator_cell(4, AlignKind::Right), "---:");
        assert_eq!(separator_cell(5, AlignKind::Center), ":---:");
        assert_eq!(separator_cell(3, AlignKind::None), "---");

        assert_eq!(separator_min_width(AlignKind::Center), 5);
        assert_eq!(separator_min_width(AlignKind::Left), 4);
        assert_eq!(separator_min_width(AlignKind::Right), 4);
        assert_eq!(separator_min_width(AlignKind::None), 3);
    }

    #[test]
    fn plain_text_lines_split_on_newlines() {
        let lines = plain_text_lines("first\nsecond");
        assert_eq!(line_text(&lines[0]), "first");
        assert_eq!(line_text(&lines[1]), "second");
    }

    #[test]
    fn push_span_merges_adjacent_spans_with_same_style() {
        let mut line = Line::from(Vec::<Span<'static>>::new());
        push_span(&mut line, "", Style::default());
        push_span(&mut line, "abc", Style::default());
        push_span(&mut line, "def", Style::default());
        push_span(&mut line, "g", Style::default().fg(theme::ERROR_RED));

        assert_eq!(line.spans.len(), 2);
        assert_eq!(line.spans[0].content.as_ref(), "abcdef");
        assert_eq!(line.spans[1].content.as_ref(), "g");
    }

    #[test]
    fn push_rendered_lines_appends_after_open_line() {
        let mut builder = LineBuilder::new();
        builder.push_rendered_lines(Vec::new());
        builder.push_text("prefix", 0, &[]);
        builder.push_rendered_lines(vec![
            line_from_text("table-1", Style::default()),
            line_from_text("table-2", Style::default()),
        ]);
        let lines = builder.finish();

        assert_eq!(line_text(&lines[0]), "prefix");
        assert_eq!(line_text(&lines[1]), "table-1");
        assert_eq!(line_text(&lines[2]), "table-2");
    }

    #[test]
    fn table_ast_rows_recovers_cells_from_tree() {
        let tree = ::markdown::to_mdast("| h1 | h2 |\n| - | - |\n| a | b |", &ParseOptions::gfm())
            .expect("table should parse");
        let table = match &tree {
            Node::Root(root) => root.children.iter().find_map(|node| match node {
                Node::Table(table) => Some(table),
                _ => None,
            }),
            _ => None,
        }
        .expect("tree should contain a table");

        let rows = table_ast_rows(table);
        assert_eq!(
            rows,
            vec![
                vec!["h1".to_string(), "h2".to_string()],
                vec!["a".to_string(), "b".to_string()],
            ]
        );
    }

    #[test]
    fn render_user_highlights_commands_and_skills_outside_code() {
        let skills = HashSet::from(["review-agent".to_string()]);
        let lines = render_user(
            "/goal 用 $review-agent 审查，代码 `$review-agent` 与 $HOME 不高亮",
            Some(&skills),
        );
        let spans = &lines[0].spans;
        assert!(spans.iter().any(|span| {
            span.content.as_ref() == "/goal" && span.style == theme::prompt_command_style()
        }));
        assert!(spans.iter().any(|span| {
            span.content.as_ref() == "$review-agent" && span.style == theme::prompt_skill_style()
        }));
        assert!(spans.iter().any(|span| {
            span.content.as_ref() == "`$review-agent`" && span.style == inline_code_style()
        }));
        assert!(!spans.iter().any(|span| {
            span.content.contains("$HOME") && span.style == theme::prompt_skill_style()
        }));

        let quoted = render_user("> 引用内容\n\n继续处理", Some(&skills));
        assert_eq!(quoted[0].spans[0].style, theme::prompt_quote_style());
    }
}
