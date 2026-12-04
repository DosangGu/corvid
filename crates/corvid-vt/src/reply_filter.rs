use super::DEVICE_ATTRIBUTES;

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

fn numeric_fields(bytes: &[u8], count: Option<usize>) -> bool {
    let fields = bytes.split(|&byte| byte == b';');
    count.is_none_or(|count| fields.clone().count() == count)
        && fields
            .into_iter()
            .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
}
