use crate::DEVICE_ATTRIBUTES;

const MAX_OSC21_REPLY_ENTRIES: usize = 528;

pub(super) fn profile_reply(bytes: &[u8]) -> Option<&[u8]> {
    if let Some(osc) = bytes.strip_prefix(b"\x1b]") {
        let body = osc
            .strip_suffix(b"\x07")
            .or_else(|| osc.strip_suffix(b"\x1b\\"))?;
        if let Some(rgb) = body
            .strip_prefix(b"10;rgb:")
            .or_else(|| body.strip_prefix(b"11;rgb:"))
            .or_else(|| body.strip_prefix(b"12;rgb:"))
        {
            return osc_rgb_triplet(rgb).then_some(bytes);
        }
        if let Some(rest) = body.strip_prefix(b"4;")
            && let Some((index, rgb)) = split_once_bytes(rest, b";rgb:")
            && valid_palette_index(index)
            && osc_rgb_triplet(rgb)
        {
            return Some(bytes);
        }
        if let Some(rest) = body.strip_prefix(b"21;")
            && valid_osc21_reply(rest)
        {
            return Some(bytes);
        }
        if body == b"7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth" {
            return Some(bytes);
        }
        return None;
    }

    if let Some(dcs) = bytes
        .strip_prefix(b"\x1bP")
        .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
    {
        if let Some(version) = dcs.strip_prefix(b">|") {
            return (version.len() <= 128
                && version.iter().all(|byte| (0x20..=0x7e).contains(byte)))
            .then_some(bytes);
        }
        let payload = dcs
            .strip_prefix(b"1+r")
            .or_else(|| dcs.strip_prefix(b"0+r"))?;
        return payload
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b'=' | b';'))
            .then_some(bytes);
    }

    if let Some(apc) = bytes
        .strip_prefix(b"\x1b_G")
        .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
    {
        return (apc.len() <= 512 && apc.iter().all(|byte| (0x20..=0x7e).contains(byte)))
            .then_some(bytes);
    }

    let body = bytes.strip_prefix(b"\x1b[")?;
    if body == b"0n" {
        Some(bytes)
    } else if let Some(decrqm) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"$y"))
        && let Some((mode, status)) = split_once_bytes(decrqm, b";")
        && numeric_fields(mode, Some(1))
        && matches!(status, b"0" | b"1" | b"2" | b"3" | b"4")
    {
        Some(bytes)
    } else if let Some(attributes) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"c"))
    {
        numeric_fields(attributes, None).then_some(DEVICE_ATTRIBUTES.as_bytes())
    } else if let Some(attributes) = body
        .strip_prefix(b">")
        .and_then(|rest| rest.strip_suffix(b"c"))
    {
        numeric_fields(attributes, None).then_some(bytes)
    } else if let Some(cursor) = body.strip_suffix(b"R") {
        numeric_fields(cursor, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"4;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"6;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"8;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"48;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(4)).then_some(bytes)
    } else if let Some(scheme) = body
        .strip_prefix(b"?997;")
        .and_then(|rest| rest.strip_suffix(b"n"))
    {
        matches!(scheme, b"1" | b"2").then_some(bytes)
    } else if let Some(kitty) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"u"))
    {
        numeric_fields(kitty, Some(1)).then_some(bytes)
    } else {
        None
    }
}

fn split_once_bytes<'a>(bytes: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let pos = bytes
        .windows(needle.len())
        .position(|window| window == needle)?;
    Some((&bytes[..pos], &bytes[pos + needle.len()..]))
}

fn valid_palette_index(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= 3
        && bytes.iter().all(u8::is_ascii_digit)
        && std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.parse::<u8>().ok())
            .is_some()
}

fn osc_rgb_triplet(bytes: &[u8]) -> bool {
    let mut parts = bytes.split(|&byte| byte == b'/');
    let Some(r) = parts.next() else { return false };
    let Some(g) = parts.next() else { return false };
    let Some(b) = parts.next() else { return false };
    parts.next().is_none()
        && [r, g, b]
            .into_iter()
            .all(|part| (1..=4).contains(&part.len()) && part.iter().all(u8::is_ascii_hexdigit))
}

fn valid_osc21_reply(rest: &[u8]) -> bool {
    if rest.is_empty() {
        return false;
    }
    let mut count = 0usize;
    for entry in rest.split(|&byte| byte == b';') {
        count += 1;
        if count > MAX_OSC21_REPLY_ENTRIES {
            return false;
        }
        let Some((key, value)) = split_once_bytes(entry, b"=") else {
            return false;
        };
        if !valid_osc21_key(key) || !valid_osc21_value(value) {
            return false;
        }
    }
    count > 0
}

fn valid_osc21_key(key: &[u8]) -> bool {
    matches!(key, b"foreground" | b"background" | b"cursor") || valid_palette_index(key)
}

fn valid_osc21_value(value: &[u8]) -> bool {
    value.is_empty() || value.strip_prefix(b"rgb:").is_some_and(osc_rgb_triplet)
}

fn numeric_fields(bytes: &[u8], count: Option<usize>) -> bool {
    let fields = bytes.split(|&byte| byte == b';');
    count.is_none_or(|count| fields.clone().count() == count)
        && fields
            .into_iter()
            .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
}

#[cfg(test)]
mod tests {
    use super::profile_reply;

    #[test]
    fn allows_valid_osc21_multi_color_and_unset_replies() {
        let bel = b"\x1b]21;foreground=rgb:d4/d4/d8;background=;cursor=rgb:11/22/33;0=rgb:00/00/00;255=rgb:ee/ee/ee\x07";
        assert_eq!(profile_reply(bel), Some(bel.as_slice()));

        let st = b"\x1b]21;196=rgb:ff/00/00\x1b\\";
        assert_eq!(profile_reply(st), Some(st.as_slice()));
    }

    #[test]
    fn rejects_malformed_or_oversized_osc21_replies() {
        assert_eq!(profile_reply(b"\x1b]21;\x07"), None);
        assert_eq!(
            profile_reply(b"\x1b]21;selection_foreground=rgb:11/22/33\x07"),
            None
        );
        assert_eq!(profile_reply(b"\x1b]21;256=rgb:11/22/33\x07"), None);
        assert_eq!(profile_reply(b"\x1b]21;foreground=#112233\x07"), None);
        assert_eq!(profile_reply(b"\x1b]21;foreground=rgb:11/22\x07"), None);
        assert_eq!(profile_reply(b"\x1b]21;foreground\x07"), None);

        let too_many = format!(
            "\x1b]21;{}\x07",
            std::iter::repeat_n("0=rgb:00/00/00", 529)
                .collect::<Vec<_>>()
                .join(";")
        );
        assert_eq!(profile_reply(too_many.as_bytes()), None);
    }

    #[test]
    fn allows_valid_osc7501_query_replies_and_rejects_variants() {
        let st =
            b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";
        assert_eq!(profile_reply(st), Some(st.as_slice()));

        let bel =
            b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07";
        assert_eq!(profile_reply(bel), Some(bel.as_slice()));

        assert_eq!(profile_reply(b"\x1b]7501;state=working\x07"), None);
        assert_eq!(profile_reply(b"\x1b]7501;?\x1b\\"), None);
    }
}
