use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use corvid_ai_agents::intelligence::NormalizedAgent;
use corvid_ai_agents::projection::{ProjectedSlot, StatusTone, sanitize_display_text};
use corvid_plugin_sdk::{HostConnection, HostInfo};
use sha2::{Digest, Sha256};

const BG_DARK: &str = "#111113";
const CARD_PANEL: &str = "#18181b";
const CARD_EMPTY: &str = "#141416";
const BORDER_DEFAULT: &str = "#27272c";
const TEXT_PRIMARY: &str = "#ededf0";
const TEXT_MUTED: &str = "#8b8b95";
const COLOR_WORKING: &str = "#8bb8e8";
const COLOR_ATTENTION: &str = "#e5a93c";
const COLOR_RESPONSE: &str = "#6bc48d";
const COLOR_ERROR: &str = "#e5737d";
const FONT_FAMILY: &str = "system-ui, -apple-system, 'Segoe UI', sans-serif";

/// Suppresses redundant `setImage` calls when a key's rendered SVG bytes are unchanged.
#[derive(Debug, Default)]
pub struct RenderCache {
    hashes: HashMap<String, [u8; 32]>,
}

impl RenderCache {
    pub fn should_emit(&mut self, context: &str, svg: &str) -> bool {
        let digest = Sha256::digest(svg.as_bytes());
        let hash: [u8; 32] = digest.into();
        if self.hashes.get(context) == Some(&hash) {
            return false;
        }
        self.hashes.insert(context.to_owned(), hash);
        true
    }

    pub fn invalidate(&mut self, context: &str) {
        self.hashes.remove(context);
    }
}

pub fn encode_svg_data_uri(svg: &str) -> String {
    let encoded = BASE64_STANDARD.encode(svg.as_bytes());
    format!("data:image/svg+xml;base64,{encoded}")
}

fn tone_palette(tone: StatusTone) -> (&'static str, &'static str) {
    match tone {
        StatusTone::Working => (COLOR_WORKING, "#1a2533"),
        StatusTone::Attention => (COLOR_ATTENTION, "#2e2313"),
        StatusTone::Response => (COLOR_RESPONSE, "#15291e"),
        StatusTone::Error => (COLOR_ERROR, "#2f181c"),
        StatusTone::Muted => (TEXT_MUTED, CARD_PANEL),
    }
}

fn xml_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Wraps sanitized text into at most `max_lines` lines using Unicode `char` boundaries.
fn wrap_lines(text: &str, max_chars_per_line: usize, max_lines: usize) -> Vec<String> {
    let clean = sanitize_display_text(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() || max_lines == 0 || max_chars_per_line == 0 {
        return Vec::new();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    for (idx, word) in words.iter().enumerate() {
        let word_len = word.chars().count();
        let remaining_words = words.len() - idx - 1;
        let is_last_line = lines.len() + 1 == max_lines;

        if current.is_empty() {
            if word_len <= max_chars_per_line {
                current.push_str(word);
                current_len = word_len;
            } else if is_last_line {
                lines.push(truncate_chars(word, max_chars_per_line));
                return lines;
            } else {
                let head: String = word.chars().take(max_chars_per_line).collect();
                let tail: String = word.chars().skip(max_chars_per_line).collect();
                lines.push(head);
                current = truncate_chars(&tail, max_chars_per_line);
                current_len = current.chars().count();
                if lines.len() + 1 == max_lines && remaining_words > 0 {
                    lines.push(truncate_chars(&current, max_chars_per_line));
                    return lines;
                }
            }
            continue;
        }

        if current_len + 1 + word_len <= max_chars_per_line {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
            continue;
        }

        if is_last_line {
            lines.push(truncate_chars(&current, max_chars_per_line));
            return lines;
        }
        lines.push(current);
        if word_len > max_chars_per_line {
            current = truncate_chars(word, max_chars_per_line);
            current_len = current.chars().count();
        } else {
            current = (*word).to_owned();
            current_len = word_len;
        }
    }

    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    lines
}

fn render_disconnected_tile(label: &str) -> String {
    let escaped = xml_escape(label);
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_EMPTY}" stroke="{BORDER_DEFAULT}" stroke-width="2"/>
  <text x="72" y="64" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="15" font-weight="700" fill="{TEXT_MUTED}">CORVID</text>
  <text x="72" y="88" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="13" font-weight="600" fill="#63636c">{escaped}</text>
</svg>"##
    )
}

pub fn render_agent_slot_svg(
    slot: Option<&ProjectedSlot>,
    connected: bool,
    provider_label: Option<&str>,
    multi_host: bool,
) -> String {
    if !connected {
        return render_disconnected_tile("OFFLINE");
    }
    let Some(slot) = slot else {
        return format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_EMPTY}" stroke="{BORDER_DEFAULT}" stroke-width="2"/>
</svg>"##
        );
    };

    let (accent, grad_top) = tone_palette(slot.status.tone);
    let border = if slot.status.tone == StatusTone::Muted {
        BORDER_DEFAULT
    } else {
        accent
    };
    let status_text = xml_escape(&truncate_chars(slot.status.label.as_ref(), 14));

    let title_lines = wrap_lines(&slot.title, 12, 2);
    let title_svg = match title_lines.as_slice() {
        [] => String::new(),
        [only] => format!(
            r##"<text x="16" y="79" font-family="{FONT_FAMILY}" font-size="18" font-weight="700" fill="{TEXT_PRIMARY}">{}</text>"##,
            xml_escape(only)
        ),
        [first, second] => format!(
            r##"<text x="16" y="70" font-family="{FONT_FAMILY}" font-size="17" font-weight="700" fill="{TEXT_PRIMARY}">{}</text>
  <text x="16" y="92" font-family="{FONT_FAMILY}" font-size="17" font-weight="700" fill="{TEXT_PRIMARY}">{}</text>"##,
            xml_escape(first),
            xml_escape(second)
        ),
        _ => String::new(),
    };

    let working_dot = if slot.status.active_working_dot {
        format!(r##"<circle cx="104" cy="24" r="5" fill="{COLOR_WORKING}"/>"##)
    } else {
        String::new()
    };

    let pin_svg = if slot.pinned {
        format!(
            r##"<g data-role="pin">
    <circle cx="120" cy="24" r="7" fill="{accent}" fill-opacity="0.22" stroke="{accent}" stroke-width="1.5"/>
    <circle cx="120" cy="24" r="2.5" fill="{accent}"/>
  </g>"##
        )
    } else {
        String::new()
    };

    let footer_raw = match (
        provider_label.map(sanitize_display_text),
        multi_host.then(|| sanitize_display_text(&slot.host_label)),
    ) {
        (Some(provider), Some(host)) if !provider.is_empty() && !host.is_empty() => {
            format!(
                "{} · {}",
                truncate_chars(&provider, 8),
                truncate_chars(&host, 8)
            )
        }
        (Some(provider), _) if !provider.is_empty() => truncate_chars(&provider, 16),
        (_, Some(host)) if !host.is_empty() => truncate_chars(&host, 16),
        _ => String::new(),
    };
    let footer_svg = if footer_raw.is_empty() {
        String::new()
    } else {
        format!(
            r##"<text x="16" y="122" font-family="{FONT_FAMILY}" font-size="12" font-weight="500" fill="{TEXT_MUTED}">{}</text>"##,
            xml_escape(&footer_raw)
        )
    };

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="{grad_top}"/>
      <stop offset="100%" stop-color="{CARD_PANEL}"/>
    </linearGradient>
  </defs>
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="url(#bg)" stroke="{border}" stroke-width="3"/>
  <circle cx="22" cy="24" r="5" fill="{accent}"/>
  <text x="33" y="29" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{accent}">{status_text}</text>
  {working_dot}
  {pin_svg}
  {title_svg}
  {footer_svg}
</svg>"##
    )
}

pub fn render_queue_page_svg(
    overflow: usize,
    overflow_waiting: usize,
    page: usize,
    total_pages: usize,
    connected: bool,
) -> String {
    if !connected {
        return render_disconnected_tile("QUEUE");
    }
    let display_pages = total_pages.max(1);
    let display_page = page.min(display_pages - 1) + 1;
    let border = if overflow_waiting > 0 {
        COLOR_ATTENTION
    } else if overflow > 0 {
        COLOR_WORKING
    } else {
        BORDER_DEFAULT
    };
    let count_color = if overflow > 0 {
        TEXT_PRIMARY
    } else {
        TEXT_MUTED
    };
    let waiting_svg = if overflow_waiting > 0 {
        format!(
            r##"<rect x="34" y="96" width="76" height="22" rx="11" fill="{COLOR_ATTENTION}" fill-opacity="0.22" stroke="{COLOR_ATTENTION}" stroke-width="1.5"/>
  <text x="72" y="111" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{COLOR_ATTENTION}">{overflow_waiting} waiting</text>"##
        )
    } else {
        format!(
            r##"<text x="72" y="111" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="13" font-weight="600" fill="{TEXT_MUTED}">Page {display_page}/{display_pages}</text>"##
        )
    };

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_PANEL}" stroke="{border}" stroke-width="3"/>
  <text x="72" y="34" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{TEXT_MUTED}">QUEUE</text>
  <text x="72" y="76" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="38" font-weight="800" fill="{count_color}">+{overflow}</text>
  {waiting_svg}
</svg>"##
    )
}

pub fn render_focus_next_svg(
    next: Option<&NormalizedAgent>,
    waiting_count: usize,
    connected: bool,
) -> String {
    if !connected {
        return render_disconnected_tile("NEXT");
    }
    let Some(agent) = next else {
        return format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_EMPTY}" stroke="{BORDER_DEFAULT}" stroke-width="2"/>
  <text x="72" y="54" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{TEXT_MUTED}">NEXT</text>
  <text x="72" y="86" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="20" font-weight="700" fill="{TEXT_MUTED}">All clear</text>
</svg>"##
        );
    };

    let accent = if agent.pending_requests > 0 {
        COLOR_ATTENTION
    } else if agent.badge == corvid_ai_agents::intelligence::AgentBadge::Error {
        COLOR_ERROR
    } else {
        COLOR_RESPONSE
    };
    let raw_title = agent.session_title.as_deref().unwrap_or("Agent");
    let title = xml_escape(&truncate_chars(&sanitize_display_text(raw_title), 12));
    let badge_text = if waiting_count > 1 {
        format!("{waiting_count} waiting")
    } else {
        "Focus now".to_owned()
    };

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_PANEL}" stroke="{accent}" stroke-width="3"/>
  <text x="72" y="34" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{accent}">NEXT</text>
  <text x="72" y="72" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="18" font-weight="700" fill="{TEXT_PRIMARY}">{title}</text>
  <text x="72" y="108" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="13" font-weight="700" fill="{accent}">{badge_text}</text>
</svg>"##
    )
}

pub fn render_hosts_status_svg(hosts: &[HostInfo], connected: bool) -> String {
    if !connected {
        return render_disconnected_tile("HOSTS");
    }
    let ready = hosts
        .iter()
        .filter(|host| host.connection == HostConnection::Ready)
        .count();
    let connecting = hosts
        .iter()
        .filter(|host| host.connection == HostConnection::Connecting)
        .count();
    let offline = hosts.len().saturating_sub(ready + connecting);

    let border = if offline > 0 {
        COLOR_ERROR
    } else if connecting > 0 {
        COLOR_ATTENTION
    } else if ready > 0 {
        COLOR_RESPONSE
    } else {
        BORDER_DEFAULT
    };

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144" width="144" height="144">
  <rect width="144" height="144" fill="{BG_DARK}"/>
  <rect x="6" y="6" width="132" height="132" rx="16" fill="{CARD_PANEL}" stroke="{border}" stroke-width="3"/>
  <text x="72" y="32" text-anchor="middle" font-family="{FONT_FAMILY}" font-size="12" font-weight="700" fill="{TEXT_MUTED}">HOSTS</text>
  <circle cx="30" cy="58" r="5" fill="{COLOR_RESPONSE}"/>
  <text x="44" y="63" font-family="{FONT_FAMILY}" font-size="15" font-weight="700" fill="{TEXT_PRIMARY}">{ready} ready</text>
  <circle cx="30" cy="86" r="5" fill="{COLOR_ATTENTION}"/>
  <text x="44" y="91" font-family="{FONT_FAMILY}" font-size="14" font-weight="600" fill="{TEXT_MUTED}">{connecting} syncing</text>
  <circle cx="30" cy="112" r="5" fill="{COLOR_ERROR}"/>
  <text x="44" y="117" font-family="{FONT_FAMILY}" font-size="14" font-weight="600" fill="{TEXT_MUTED}">{offline} offline</text>
</svg>"##
    )
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use corvid_ai_agents::intelligence::AgentKey;
    use corvid_ai_agents::projection::{AgentStatusDisplay, SlotPriority};
    use uuid::Uuid;

    use super::*;

    #[test]
    fn escapes_xml_and_wraps_multibyte_korean_titles_safely() {
        let slot = ProjectedSlot {
            key: AgentKey {
                host_id: Uuid::new_v4(),
                epoch: Uuid::new_v4(),
                terminal_id: Uuid::new_v4(),
            },
            host_label: "dev<box>&1".to_owned(),
            pinned: true,
            priority: SlotPriority::default(),
            status: AgentStatusDisplay {
                label: Cow::Borrowed("Needs input"),
                tone: StatusTone::Attention,
                active_working_dot: true,
            },
            title: "스트림덱 연동 <테스트> 작업 진행중입니다".to_owned(),
            waiting: true,
        };

        let svg = render_agent_slot_svg(Some(&slot), true, Some("Claude"), true);
        assert!(svg.contains("&lt;테스트&gt;"));
        assert!(!svg.contains("<테스트>"));
        assert!(svg.contains(r#"data-role="pin""#));
        assert!(svg.contains(COLOR_WORKING));
        assert!(svg.contains("dev&lt;box…"));

        let uri = encode_svg_data_uri(&svg);
        assert!(uri.starts_with("data:image/svg+xml;base64,"));
    }

    #[test]
    fn render_cache_suppresses_duplicates_until_invalidated() {
        let mut cache = RenderCache::default();
        assert!(cache.should_emit("ctx-1", "<svg>a</svg>"));
        assert!(!cache.should_emit("ctx-1", "<svg>a</svg>"));
        assert!(cache.should_emit("ctx-1", "<svg>b</svg>"));
        cache.invalidate("ctx-1");
        assert!(cache.should_emit("ctx-1", "<svg>b</svg>"));
    }
}
