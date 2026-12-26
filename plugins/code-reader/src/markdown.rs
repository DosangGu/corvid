#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpChip {
    pub label: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading(String),
    Paragraph(String),
    Bullet(String),
    CodeBlock(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedMarkdown {
    pub blocks: Vec<MarkdownBlock>,
    pub jump_chips: Vec<JumpChip>,
}

/// Passive, sanitized Markdown parser for walkthrough explanations.
/// Never executes scripts, rejects unsafe URI schemes, and keeps jump chips workspace-confined.
pub fn parse_safe_markdown(input: &str) -> ParsedMarkdown {
    let mut blocks = Vec::new();
    let mut jump_chips = Vec::new();
    let mut in_code = false;
    let mut code_lines = Vec::new();

    for raw_line in input.lines() {
        let line = sanitize_line(raw_line);
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_code {
                blocks.push(MarkdownBlock::CodeBlock(std::mem::take(&mut code_lines)));
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_lines.push(line);
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        extract_jump_chips(trimmed, &mut jump_chips);
        if let Some(rest) = trimmed.strip_prefix('#') {
            let text = rest.trim_start_matches('#').trim();
            if !text.is_empty() {
                blocks.push(MarkdownBlock::Heading(text.to_owned()));
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            blocks.push(MarkdownBlock::Bullet(rest.trim().to_owned()));
        } else {
            blocks.push(MarkdownBlock::Paragraph(trimmed.to_owned()));
        }
    }
    if in_code && !code_lines.is_empty() {
        blocks.push(MarkdownBlock::CodeBlock(code_lines));
    }
    ParsedMarkdown { blocks, jump_chips }
}

fn sanitize_line(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control() || *ch == '\t')
        .collect()
}

fn is_safe_workspace_rel_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 256
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(':')
        || path.contains('\0')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("javascript") || lower.starts_with("data") {
        return false;
    }
    !path
        .split(['/', '\\'])
        .any(|seg| seg == ".." || seg.is_empty())
}

fn parse_line_range(raw: &str) -> Option<(u32, Option<u32>)> {
    let trimmed = raw.trim_start_matches(['L', 'l']);
    if let Some((a, b)) = trimmed.split_once('-') {
        let start = a.trim_start_matches(['L', 'l']).parse::<u32>().ok()?;
        let end = b.trim_start_matches(['L', 'l']).parse::<u32>().ok()?;
        if start == 0 || end < start {
            return None;
        }
        return Some((start, (end > start).then_some(end)));
    }
    let start = trimmed.parse::<u32>().ok()?;
    (start > 0).then_some((start, None))
}

fn extract_jump_chips(line: &str, out: &mut Vec<JumpChip>) {
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(']') else {
            break;
        };
        let label = &after_open[..close];
        let after_close = &after_open[close + 1..];

        // Check markdown link `[label](code://path#L10-L20)`
        if let Some(after_paren) = after_close.strip_prefix('(')
            && let Some(end_paren) = after_paren.find(')')
        {
            let target = after_paren[..end_paren].trim();
            if let Some(code_target) = target.strip_prefix("code://")
                && let Some(chip) = parse_code_target(label, code_target)
            {
                push_unique(out, chip);
            }
            rest = &after_paren[end_paren + 1..];
            continue;
        }

        // Check shorthand `[src/main.rs:42]` or `[src/main.rs:42-50]`
        if let Some((path, range_raw)) = label.rsplit_once(':')
            && is_safe_workspace_rel_path(path)
            && let Some((start_line, end_line)) = parse_line_range(range_raw)
        {
            push_unique(
                out,
                JumpChip {
                    label: label.to_owned(),
                    path: path.to_owned(),
                    start_line,
                    end_line,
                },
            );
        }
        rest = after_close;
    }
}

fn parse_code_target(label: &str, target: &str) -> Option<JumpChip> {
    let (path, frag) = match target.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (target, None),
    };
    if !is_safe_workspace_rel_path(path) {
        return None;
    }
    let (start_line, end_line) = frag.and_then(parse_line_range).unwrap_or((1, None));
    Some(JumpChip {
        label: if label.is_empty() {
            format!("{path}:{start_line}")
        } else {
            label.to_owned()
        },
        path: path.to_owned(),
        start_line,
        end_line,
    })
}

fn push_unique(out: &mut Vec<JumpChip>, chip: JumpChip) {
    if out.len() < 32 && !out.contains(&chip) {
        out.push(chip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_safe_markdown_and_rejects_traversal_and_unsafe_links() {
        let md = "# Overview\n\
                  See [src/main.rs:12-18] and [auth](code://src/auth.rs#L40).\n\
                  Bad: [evil](javascript:alert(1)) [esc](code://../secret#L1) [abs](code:///etc/passwd#L1)\n\
                  - bullet\n\
                  ```rust\n\
                  fn ok() {}\n\
                  ```\n";
        let parsed = parse_safe_markdown(md);
        assert!(matches!(parsed.blocks[0], MarkdownBlock::Heading(_)));
        assert!(
            parsed
                .blocks
                .iter()
                .any(|b| matches!(b, MarkdownBlock::Bullet(_)))
        );
        assert!(
            parsed
                .blocks
                .iter()
                .any(|b| matches!(b, MarkdownBlock::CodeBlock(_)))
        );
        assert_eq!(parsed.jump_chips.len(), 2);
        assert_eq!(parsed.jump_chips[0].path, "src/main.rs");
        assert_eq!(parsed.jump_chips[0].start_line, 12);
        assert_eq!(parsed.jump_chips[0].end_line, Some(18));
        assert_eq!(parsed.jump_chips[1].path, "src/auth.rs");
        assert_eq!(parsed.jump_chips[1].start_line, 40);
    }
}
