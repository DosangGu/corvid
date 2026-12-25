use corvid_protocol::wire::{DirectoryEntry, DirectoryListing};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Breadcrumb {
    pub(super) label: String,
    pub(super) path: String,
    pub(super) clickable: bool,
}

fn is_separator(ch: char) -> bool {
    matches!(ch, '/' | '\\')
}

fn is_windows_drive_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && is_separator(bytes[2] as char)
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_root_path(path: &str) -> bool {
    path == "/" || path == "\\" || is_windows_drive_root(path)
}

pub(super) fn host_separator(listing: Option<&DirectoryListing>, input: &str) -> char {
    let is_windows = |path: &str| path.contains('\\') || has_windows_drive_prefix(path);
    if let Some(listing) = listing
        && (is_windows(&listing.directory) || is_windows(&listing.home))
    {
        return '\\';
    }
    if is_windows(input) { '\\' } else { '/' }
}

pub(super) fn strip_trailing_separator(path: &str) -> &str {
    let mut trimmed = path;
    while trimmed.len() > 1
        && !is_windows_drive_root(trimmed)
        && trimmed.chars().next_back().is_some_and(is_separator)
    {
        let last_len = trimmed.chars().next_back().map_or(0, char::len_utf8);
        trimmed = &trimmed[..trimmed.len() - last_len];
    }
    trimmed
}

pub(super) fn with_trailing_separator(path: &str, sep: char) -> String {
    if path.is_empty() {
        return String::new();
    }
    if path.chars().next_back().is_some_and(is_separator) {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len() + sep.len_utf8());
    out.push_str(path);
    out.push(sep);
    out
}

pub(super) fn split_dir_and_filter(input: &str) -> (&str, &str) {
    if input.is_empty() || input == "~" {
        return (input, "");
    }
    if input.chars().next_back().is_some_and(is_separator) {
        return (strip_trailing_separator(input), "");
    }
    let Some((pos, _)) = input.char_indices().rev().find(|(_, ch)| is_separator(*ch)) else {
        return ("", input);
    };
    let dir_end = pos + 1;
    let dir_with_sep = &input[..dir_end];
    let dir = strip_trailing_separator(dir_with_sep);
    let filter = &input[dir_end..];
    (dir, filter)
}

fn normalize_for_compare(path: &str, sep: char) -> String {
    let stripped = strip_trailing_separator(path);
    if sep == '\\' {
        stripped.replace('/', "\\").to_lowercase()
    } else {
        stripped.to_owned()
    }
}

pub(super) fn matches_listing_directory(listing_dir: &str, input_dir: &str, home: &str) -> bool {
    let sep = if listing_dir.contains('\\') || has_windows_drive_prefix(listing_dir) {
        '\\'
    } else {
        '/'
    };
    let target = normalize_for_compare(listing_dir, sep);
    if input_dir.is_empty() || input_dir == "~" {
        return !home.is_empty() && target == normalize_for_compare(home, sep);
    }
    if let Some(rest) = input_dir
        .strip_prefix("~/")
        .or_else(|| input_dir.strip_prefix("~\\"))
    {
        if home.is_empty() {
            return false;
        }
        let mut expanded = with_trailing_separator(home, sep);
        expanded.push_str(rest);
        return target == normalize_for_compare(&expanded, sep);
    }
    target == normalize_for_compare(input_dir, sep)
}

pub(super) fn exact_name_match(entry_name: &str, filter: &str, sep: char) -> bool {
    if sep == '\\' {
        entry_name.to_lowercase() == filter.to_lowercase()
    } else {
        entry_name == filter
    }
}

fn match_rank_lower(name: &str, name_lower: &str, filter: &str, filter_lower: &str) -> Option<u8> {
    if filter.is_empty() || name.starts_with(filter) {
        Some(0)
    } else if name_lower.starts_with(filter_lower) {
        Some(1)
    } else if name_lower.contains(filter_lower) {
        Some(2)
    } else {
        None
    }
}

pub(super) fn client_filter_entries(
    entries: &[DirectoryEntry],
    filter: &str,
) -> Vec<DirectoryEntry> {
    if filter.is_empty() {
        return entries.to_vec();
    }
    let filter_lower = filter.to_lowercase();
    let mut ranked: Vec<(u8, String, &DirectoryEntry)> = entries
        .iter()
        .filter_map(|entry| {
            let name_lower = entry.name.to_lowercase();
            let rank = match_rank_lower(&entry.name, &name_lower, filter, &filter_lower)?;
            Some((rank, name_lower, entry))
        })
        .collect();
    ranked.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.name.cmp(&b.2.name))
    });
    ranked
        .into_iter()
        .map(|(_, _, entry)| entry.clone())
        .collect()
}

fn chars_eq_ignore_case(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    let mut text_chars = text.chars();
    for p in prefix.chars() {
        let Some(t) = text_chars.next() else {
            return false;
        };
        if !chars_eq_ignore_case(t, p) {
            return false;
        }
    }
    true
}

pub(super) fn longest_common_prefix(entries: &[DirectoryEntry], filter: &str) -> Option<String> {
    if entries.len() <= 1 || filter.is_empty() {
        return None;
    }
    let first = &entries[0].name;
    let mut lcp_len = first.len();
    for entry in &entries[1..] {
        let mut matched_bytes = 0;
        for ((byte_idx, a), b) in first.char_indices().zip(entry.name.chars()) {
            if byte_idx >= lcp_len || !chars_eq_ignore_case(a, b) {
                break;
            }
            matched_bytes = byte_idx + a.len_utf8();
        }
        lcp_len = matched_bytes;
        if lcp_len == 0 {
            return None;
        }
    }
    let lcp = &first[..lcp_len];
    if starts_with_ignore_case(lcp, filter) && lcp.chars().count() > filter.chars().count() {
        Some(lcp.to_owned())
    } else {
        None
    }
}

pub(super) fn pop_path_segment(input: &str, sep: char) -> String {
    if input.is_empty() || input == "~" {
        return String::new();
    }
    let trimmed = strip_trailing_separator(input);
    if is_root_path(trimmed) {
        return trimmed.to_owned();
    }
    let Some((pos, _)) = trimmed
        .char_indices()
        .rev()
        .find(|(_, ch)| is_separator(*ch))
    else {
        return String::new();
    };
    let parent_end = pos + 1;
    let parent = &trimmed[..parent_end];
    if is_root_path(parent) {
        parent.to_owned()
    } else {
        let without_sep = strip_trailing_separator(parent);
        with_trailing_separator(without_sep, sep)
    }
}

pub(super) fn breadcrumbs(directory: &str, home: &str) -> Vec<Breadcrumb> {
    if directory.is_empty() {
        return Vec::new();
    }
    let sep = if directory.contains('\\') || has_windows_drive_prefix(directory) {
        '\\'
    } else {
        '/'
    };
    let clean_dir = strip_trailing_separator(directory);
    let clean_home = strip_trailing_separator(home);

    let mut crumbs = Vec::new();
    let remainder = if !clean_home.is_empty() {
        let dir_cmp = normalize_for_compare(clean_dir, sep);
        let home_cmp = normalize_for_compare(clean_home, sep);
        if dir_cmp == home_cmp {
            crumbs.push(Breadcrumb {
                label: "~".into(),
                path: clean_home.to_owned(),
                clickable: true,
            });
            ""
        } else if let Some(rest) = clean_dir
            .get(clean_home.len()..)
            .filter(|rest| dir_cmp.starts_with(&home_cmp) && rest.starts_with(is_separator))
        {
            crumbs.push(Breadcrumb {
                label: "~".into(),
                path: clean_home.to_owned(),
                clickable: true,
            });
            rest
        } else {
            clean_dir
        }
    } else {
        clean_dir
    };

    let mut current = if let Some(first) = crumbs.first() {
        first.path.clone()
    } else if has_windows_drive_prefix(remainder) {
        let root_end = remainder
            .char_indices()
            .nth(2)
            .map_or(remainder.len(), |(idx, _)| idx);
        let drive = &remainder[..root_end];
        let root = with_trailing_separator(drive, sep);
        crumbs.push(Breadcrumb {
            label: root.clone(),
            path: root.clone(),
            clickable: true,
        });
        root
    } else if remainder.starts_with("\\\\") {
        let parts: Vec<&str> = remainder
            .trim_start_matches('\\')
            .split('\\')
            .filter(|part| !part.is_empty())
            .collect();
        if parts.len() >= 2 {
            let root = format!("\\\\{}\\{}", parts[0], parts[1]);
            crumbs.push(Breadcrumb {
                label: root.clone(),
                path: root.clone(),
                clickable: true,
            });
            root
        } else {
            crumbs.push(Breadcrumb {
                label: remainder.to_owned(),
                path: remainder.to_owned(),
                clickable: true,
            });
            return crumbs;
        }
    } else if remainder.starts_with('/') {
        crumbs.push(Breadcrumb {
            label: "/".into(),
            path: "/".into(),
            clickable: true,
        });
        "/".into()
    } else {
        String::new()
    };

    let tail = if !crumbs.is_empty() && crumbs[0].label == "~" {
        remainder
    } else if !current.is_empty() {
        remainder.strip_prefix(&current).unwrap_or(
            remainder
                .strip_prefix(strip_trailing_separator(&current))
                .unwrap_or(remainder),
        )
    } else {
        remainder
    };

    for segment in tail.split(is_separator).filter(|seg| !seg.is_empty()) {
        let mut next = with_trailing_separator(&current, sep);
        next.push_str(segment);
        current = next;
        crumbs.push(Breadcrumb {
            label: segment.to_owned(),
            path: current.clone(),
            clickable: true,
        });
    }

    if crumbs.len() > 5 {
        let first = crumbs[0].clone();
        let tail_start = crumbs.len() - 4;
        let mut collapsed = Vec::with_capacity(6);
        collapsed.push(first);
        collapsed.push(Breadcrumb {
            label: "…".into(),
            path: String::new(),
            clickable: false,
        });
        collapsed.extend_from_slice(&crumbs[tail_start..]);
        return collapsed;
    }

    crumbs
}

pub(super) fn highlight_match_range(name: &str, filter: &str) -> Option<(usize, usize)> {
    if filter.is_empty() {
        return None;
    }
    if name.starts_with(filter) {
        return Some((0, filter.len()));
    }
    let filter_chars: Vec<char> = filter.chars().collect();
    let name_chars: Vec<(usize, char)> = name.char_indices().collect();
    if filter_chars.len() > name_chars.len() {
        return None;
    }
    let mut first_substring = None;
    for start_idx in 0..=(name_chars.len() - filter_chars.len()) {
        let matches = filter_chars
            .iter()
            .enumerate()
            .all(|(offset, fc)| chars_eq_ignore_case(name_chars[start_idx + offset].1, *fc));
        if matches {
            let start_byte = name_chars[start_idx].0;
            let last = name_chars[start_idx + filter_chars.len() - 1];
            let end_byte = last.0 + last.1.len_utf8();
            if start_idx == 0 {
                return Some((start_byte, end_byte));
            }
            if first_substring.is_none() {
                first_substring = Some((start_byte, end_byte));
            }
        }
    }
    first_substring
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[&str]) -> Vec<DirectoryEntry> {
        names
            .iter()
            .map(|name| DirectoryEntry {
                name: (*name).into(),
                path: format!("/base/{name}"),
            })
            .collect()
    }

    #[test]
    fn host_separator_and_trailing_separator_handle_unix_and_windows() {
        let unix = DirectoryListing {
            directory: "/home/dosang".into(),
            home: "/home/dosang".into(),
            ..Default::default()
        };
        assert_eq!(host_separator(Some(&unix), ""), '/');
        assert_eq!(
            with_trailing_separator("/home/dosang", '/'),
            "/home/dosang/"
        );
        assert_eq!(with_trailing_separator("/", '/'), "/");
        assert_eq!(strip_trailing_separator("/home/dosang/"), "/home/dosang");
        assert_eq!(strip_trailing_separator("/"), "/");

        let windows = DirectoryListing {
            directory: r"C:\Users\dosang".into(),
            home: r"C:\Users\dosang".into(),
            ..Default::default()
        };
        assert_eq!(host_separator(Some(&windows), ""), '\\');
        assert_eq!(
            with_trailing_separator(r"C:\Users\dosang", '\\'),
            r"C:\Users\dosang\"
        );
        assert_eq!(with_trailing_separator(r"C:\", '\\'), r"C:\");
        assert_eq!(
            strip_trailing_separator(r"C:\Users\dosang\"),
            r"C:\Users\dosang"
        );
        assert_eq!(strip_trailing_separator(r"C:\"), r"C:\");
    }

    #[test]
    fn split_dir_and_filter_covers_empty_tilde_roots_and_segments() {
        assert_eq!(split_dir_and_filter(""), ("", ""));
        assert_eq!(split_dir_and_filter("~"), ("~", ""));
        assert_eq!(split_dir_and_filter("~/"), ("~", ""));
        assert_eq!(split_dir_and_filter("/home/dosang/"), ("/home/dosang", ""));
        assert_eq!(
            split_dir_and_filter("/home/dosang/so"),
            ("/home/dosang", "so")
        );
        assert_eq!(split_dir_and_filter("/"), ("/", ""));
        assert_eq!(split_dir_and_filter("/pro"), ("/", "pro"));
        assert_eq!(split_dir_and_filter("pro"), ("", "pro"));
        assert_eq!(split_dir_and_filter(r"C:\Users\"), (r"C:\Users", ""));
        assert_eq!(split_dir_and_filter(r"C:\Users\do"), (r"C:\Users", "do"));
        assert_eq!(split_dir_and_filter(r"C:\"), (r"C:\", ""));
    }

    #[test]
    fn matches_listing_directory_expands_tilde_and_normalizes_separators() {
        assert!(matches_listing_directory(
            "/home/dosang",
            "/home/dosang",
            "/home/dosang"
        ));
        assert!(matches_listing_directory(
            "/home/dosang",
            "/home/dosang/",
            "/home/dosang"
        ));
        assert!(matches_listing_directory(
            "/home/dosang",
            "~",
            "/home/dosang"
        ));
        assert!(matches_listing_directory(
            "/home/dosang",
            "",
            "/home/dosang"
        ));
        assert!(matches_listing_directory(
            "/home/dosang/source",
            "~/source",
            "/home/dosang"
        ));
        assert!(!matches_listing_directory(
            "/home/dosang/other",
            "~/source",
            "/home/dosang"
        ));
        assert!(matches_listing_directory(
            r"C:\Users\dosang\repo",
            r"~\repo",
            r"C:\Users\dosang"
        ));
        assert!(matches_listing_directory(
            r"C:\Users\dosang\repo",
            r"c:\users\dosang\repo\",
            r"C:\Users\dosang"
        ));
    }

    #[test]
    fn client_filter_entries_matches_daemon_ranking() {
        let list = entries(&[
            "corvid-main",
            "Corvid-wt",
            "my-corvid",
            "cor-tools",
            "alpha-Corvid",
        ]);
        let filtered: Vec<_> = client_filter_entries(&list, "cor")
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            filtered,
            vec![
                "cor-tools",
                "corvid-main",
                "Corvid-wt",
                "alpha-Corvid",
                "my-corvid"
            ]
        );
    }

    #[test]
    fn longest_common_prefix_handles_all_cases() {
        assert_eq!(longest_common_prefix(&entries(&["only"]), "o"), None);
        assert_eq!(longest_common_prefix(&entries(&["alpha", "app"]), ""), None);
        assert_eq!(
            longest_common_prefix(&entries(&["corvid", "corvid-wt"]), "cor"),
            Some("corvid".into())
        );
        assert_eq!(
            longest_common_prefix(&entries(&["corvid", "corvid-wt"]), "corvid"),
            None
        );
        assert_eq!(
            longest_common_prefix(&entries(&["Corvid", "corvid-wt"]), "cor"),
            Some("Corvid".into())
        );
        assert_eq!(
            longest_common_prefix(&entries(&["my-corvid", "other-corvid"]), "corvid"),
            None
        );
    }

    #[test]
    fn pop_path_segment_removes_one_segment_at_a_time() {
        assert_eq!(
            pop_path_segment("/home/dosang/source/", '/'),
            "/home/dosang/"
        );
        assert_eq!(pop_path_segment("/home/dosang/so", '/'), "/home/dosang/");
        assert_eq!(pop_path_segment("/home/", '/'), "/");
        assert_eq!(pop_path_segment("/", '/'), "/");
        assert_eq!(pop_path_segment("~/source/", '/'), "~/");
        assert_eq!(pop_path_segment("~", '/'), "");
        assert_eq!(pop_path_segment("foo", '/'), "");
        assert_eq!(pop_path_segment(r"C:\Users\dosang\", '\\'), r"C:\Users\");
        assert_eq!(pop_path_segment(r"C:\Users\", '\\'), r"C:\");
        assert_eq!(pop_path_segment(r"C:\", '\\'), r"C:\");
    }

    #[test]
    fn breadcrumbs_shortens_home_handles_windows_and_collapses_deep_paths() {
        let home_crumbs = breadcrumbs("/home/dosang/source/DosangGu", "/home/dosang");
        assert_eq!(
            home_crumbs
                .iter()
                .map(|c| (c.label.as_str(), c.path.as_str(), c.clickable))
                .collect::<Vec<_>>(),
            vec![
                ("~", "/home/dosang", true),
                ("source", "/home/dosang/source", true),
                ("DosangGu", "/home/dosang/source/DosangGu", true),
            ]
        );

        let sibling = breadcrumbs("/home/dosang2/work", "/home/dosang");
        assert_eq!(sibling[0].label, "/");
        assert_eq!(sibling[1].label, "home");

        let deep = breadcrumbs("/a/b/c/d/e/f", "");
        assert_eq!(
            deep.iter()
                .map(|c| (c.label.as_str(), c.clickable))
                .collect::<Vec<_>>(),
            vec![
                ("/", true),
                ("…", false),
                ("c", true),
                ("d", true),
                ("e", true),
                ("f", true),
            ]
        );

        let win = breadcrumbs(r"C:\Users\dosang\source\corvid", r"C:\Users\dosang");
        assert_eq!(
            win.iter()
                .map(|c| (c.label.as_str(), c.path.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("~", r"C:\Users\dosang"),
                ("source", r"C:\Users\dosang\source"),
                ("corvid", r"C:\Users\dosang\source\corvid"),
            ]
        );
    }

    #[test]
    fn highlight_match_range_handles_unicode_and_case_folding() {
        assert_eq!(highlight_match_range("corvid", ""), None);
        assert_eq!(highlight_match_range("corvid", "cor"), Some((0, 3)));
        assert_eq!(highlight_match_range("Corvid", "cor"), Some((0, 3)));
        assert_eq!(highlight_match_range("my-Corvid", "cor"), Some((3, 6)));
        assert_eq!(
            highlight_match_range("프로젝트 한글", "한글"),
            Some((13, 19))
        );
        assert_eq!(highlight_match_range("한글-Corvid", "cor"), Some((7, 10)));
        assert_eq!(highlight_match_range("unrelated", "xyz"), None);
    }
}
