//! Lucide icons (lucide-static 1.90.0, ISC; see assets/LUCIDE-LICENSE.txt), inlined
//! so the console needs no icon font or extra request. Each is decorative
//! (`aria-hidden`): the control around it carries the accessible name.

const OPEN: &str = r#"viewBox="0 0 24 24" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true""#;

/// Magnet, for copying magnet links.
pub(super) const MAGNET_ICON: &str = concat!(
    r#"<svg width="16" height="16" fill="none" viewBox="0 0 24 24" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">"#,
    r#"<path d="m12 15 4 4"/><path d="M2.352 10.648a1.205 1.205 0 0 0 0 1.704l2.296 2.296a1.205 1.205 0 0 0 1.704 0l6.029-6.029a1 1 0 1 1 3 3l-6.029 6.029a1.205 1.205 0 0 0 0 1.704l2.296 2.296a1.205 1.205 0 0 0 1.704 0l6.365-6.367A1 1 0 0 0 8.716 4.282z"/><path d="m5 8 4 4"/></svg>"#
);

/// Icon bodies: the elements inside Lucide's 24×24 `<svg>`.
pub(super) const ROTATE_CCW: &str =
    r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/>"#;
pub(super) const X: &str = r#"<path d="M18 6 6 18"/><path d="m6 6 12 12"/>"#;
pub(super) const LINK: &str = r#"<path d="m11 6 1.5-1.5a5 5 0 0 1 8.415 3.51A5 5 0 0 1 19.5 11.5L18 13"/><path d="m13 18-1.5 1.5a5 5 0 0 1-8.415-3.51A5 5 0 0 1 4.5 12.5L6 11"/><path d="m9 15 6-6"/>"#;
pub(super) const ELLIPSIS: &str = r#"<circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/><circle cx="5" cy="12" r="1"/>"#;
pub(super) const SQUARE: &str = r#"<rect width="18" height="18" x="3" y="3" rx="2"/>"#;
pub(super) const SHARE: &str = r#"<path d="M12 2v13"/><path d="m16 6-4-4-4 4"/><path d="M4 12v8a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-8"/>"#;
pub(super) const EXTERNAL: &str = r#"<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#;
pub(super) const FILM: &str = r#"<rect width="18" height="18" x="3" y="3" rx="2"/><path d="M7 3v18"/><path d="M3 7.5h4"/><path d="M3 12h18"/><path d="M3 16.5h4"/><path d="M17 3v18"/><path d="M17 7.5h4"/><path d="M17 16.5h4"/>"#;
pub(super) const MUSIC: &str = r#"<path d="M21 16V3a1 1 0 0 0-1.28-.96l-10 2.917a1 1 0 0 0-.72.96V19"/><circle cx="18" cy="16" r="3"/><circle cx="6" cy="19" r="3"/>"#;
pub(super) const ALERT: &str = r#"<path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3"/><path d="M12 9v4"/><path d="M12 17h.01"/>"#;
pub(super) const FILE: &str = r#"<path d="M6 22a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h8a2.4 2.4 0 0 1 1.704.706l3.588 3.588A2.4 2.4 0 0 1 20 8v12a2 2 0 0 1-2 2z"/><path d="M14 2v5a1 1 0 0 0 1 1h5"/>"#;

/// A Lucide icon at `size` px. `filled` fills the shape too (the play triangle on
/// a coloured button reads better solid).
pub(super) fn icon(body: &str, size: u8, filled: bool) -> String {
    let fill = if filled { "currentColor" } else { "none" };
    format!(r#"<svg width="{size}" height="{size}" fill="{fill}" {OPEN}>{body}</svg>"#)
}

/// Icons that repeat on every card, row or file: defined once per page in
/// [`sprite`] and drawn with [`glyph`], about 60 bytes each instead of 200 to
/// 400. The name is the symbol's id without its `i-` prefix.
const SPRITE: [(&str, &str); 7] = [
    ("link", LINK),
    ("more", ELLIPSIS),
    ("x", X),
    ("again", ROTATE_CCW),
    ("film", FILM),
    ("music", MUSIC),
    ("file", FILE),
];

const PLAYER_SPRITE: &[(&str, &str)] = &[
    (
        "audio-lines",
        r#"<path d="M2 10v3"/><path d="M6 6v11"/><path d="M10 3v18"/><path d="M14 8v7"/><path d="M18 5v13"/><path d="M22 10v3"/>"#,
    ),
    (
        "pause",
        r#"<rect x="14" y="3" width="5" height="18" rx="1"/><rect x="5" y="3" width="5" height="18" rx="1"/>"#,
    ),
    (
        "skip-forward",
        r#"<path d="M21 4v16"/><path d="M6.029 4.285A2 2 0 0 0 3 6v12a2 2 0 0 0 3.029 1.715l9.997-5.998a2 2 0 0 0 .003-3.432z"/>"#,
    ),
    (
        "volume-2",
        r#"<path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z"/><path d="M16 9a5 5 0 0 1 0 6"/><path d="M19.364 18.364a9 9 0 0 0 0-12.728"/>"#,
    ),
    (
        "volume-x",
        r#"<path d="M11 4.702a.7.7 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.7.7 0 0 0 11 19.298z"/><path d="m16.5 14.5 5-5"/><path d="m16.5 9.5 5 5"/>"#,
    ),
    (
        "maximize",
        r#"<path d="M8 3H5a2 2 0 0 0-2 2v3"/><path d="M21 8V5a2 2 0 0 0-2-2h-3"/><path d="M3 16v3a2 2 0 0 0 2 2h3"/><path d="M16 21h3a2 2 0 0 0 2-2v-3"/>"#,
    ),
    (
        "minimize",
        r#"<path d="M8 3v3a2 2 0 0 1-2 2H3"/><path d="M21 8h-3a2 2 0 0 1-2-2V3"/><path d="M3 16h3a2 2 0 0 1 2 2v3"/><path d="M16 21v-3a2 2 0 0 1 2-2h3"/>"#,
    ),
    (
        "picture-in-picture-2",
        r#"<path d="M21 9V6a2 2 0 0 0-2-2H4a2 2 0 0 0-2 2v10c0 1.1.9 2 2 2h4"/><rect width="10" height="7" x="12" y="13" rx="2"/>"#,
    ),
    (
        "captions",
        r#"<rect width="18" height="14" x="3" y="5" rx="2" ry="2"/><path d="M7 15h4m4 0h2M7 11h2m4 0h4"/>"#,
    ),
    (
        "settings-2",
        r#"<path d="M14 17H5"/><path d="M19 7h-9"/><circle cx="17" cy="17" r="3"/><circle cx="7" cy="7" r="3"/>"#,
    ),
    (
        "chevrons-left",
        r#"<path d="m11 17-5-5 5-5"/><path d="m18 17-5-5 5-5"/>"#,
    ),
    (
        "chevrons-right",
        r#"<path d="m6 17 5-5-5-5"/><path d="m13 17 5-5-5-5"/>"#,
    ),
];

fn append_symbols(out: &mut String, icons: &[(&str, &str)]) {
    for (name, body) in icons {
        out.push_str(r#"<symbol id="i-"#);
        out.push_str(name);
        out.push_str(r#"" viewBox="0 0 24 24"><g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#);
        out.push_str(body);
        out.push_str("</g></symbol>");
    }
}

pub(super) fn player_sprite() -> &'static str {
    static SHEET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SHEET.get_or_init(|| {
        let mut out = String::from(r#"<svg hidden xmlns="http://www.w3.org/2000/svg">"#);
        append_symbols(&mut out, PLAYER_SPRITE);
        out.push_str("</svg>");
        out
    })
}

/// The hidden `<svg>` of symbols that [`glyph`] uses: on every console page,
/// with the play triangle filled. Built once, on the first page.
pub(super) fn sprite() -> &'static str {
    static SHEET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SHEET.get_or_init(|| {
        let mut out = String::from(
            r#"<svg hidden xmlns="http://www.w3.org/2000/svg"><symbol id="i-play" viewBox="0 0 24 24"><path fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linejoin="round" d="M5 5a2 2 0 0 1 3.008-1.728l11.997 6.998a2 2 0 0 1 .003 3.458l-12 7A2 2 0 0 1 5 19z"/></symbol>"#,
        );
        append_symbols(&mut out, &SPRITE);
        out.push_str("</svg>");
        out
    })
}

/// The sprite's icon `name` at `size` px, decorative.
pub(super) fn glyph(name: &str, size: u8) -> String {
    format!(
        r##"<svg width="{size}" height="{size}" aria-hidden="true"><use href="#i-{name}"/></svg>"##
    )
}

/// [`glyph`] inside an element that is already `aria-hidden`.
pub(super) fn glyph_in_hidden(name: &str, size: u8) -> String {
    format!(r##"<svg width="{size}" height="{size}"><use href="#i-{name}"/></svg>"##)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sheet is the same text for every page, so it is built once.
    #[test]
    fn the_sprite_is_built_once() {
        assert!(std::ptr::eq(sprite(), sprite()));
        assert!(sprite().contains(r#"<symbol id="i-more" viewBox="0 0 24 24">"#));
        assert_eq!(sprite().matches("<symbol ").count(), SPRITE.len() + 1);
    }
}
