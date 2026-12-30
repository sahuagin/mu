//! CASEMAPPING: how a server folds nick and channel case, and folding under it.

/// How an IRC server folds nick/channel case, from its advertised
/// `CASEMAPPING`. The default when a server advertises nothing is
/// [`CaseMapping::Rfc1459`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseMapping {
    /// `A-Z` fold to `a-z` only.
    Ascii,
    /// `ascii`, plus `[` `]` `\` `~` fold to `{` `}` `|` `^` — the RFC 1459 rule
    /// where those are "uppercase" forms.
    #[default]
    Rfc1459,
    /// `rfc1459` without the `~`→`^` mapping (`~` and `^` stay distinct).
    StrictRfc1459,
}

/// Fold one character to lower case per `cm`.
fn fold_char(c: char, cm: CaseMapping) -> char {
    match c {
        'A'..='Z' => c.to_ascii_lowercase(),
        '[' if cm != CaseMapping::Ascii => '{',
        ']' if cm != CaseMapping::Ascii => '}',
        '\\' if cm != CaseMapping::Ascii => '|',
        '~' if cm == CaseMapping::Rfc1459 => '^',
        _ => c,
    }
}

/// Fold a name to its canonical form under `cm`. CASEMAPPING governs nicks and
/// channel names alike, so both go through this.
pub fn fold_name(name: &str, cm: CaseMapping) -> String {
    name.chars().map(|c| fold_char(c, cm)).collect()
}

/// Fold a nick to its canonical form under `cm`. Two nicks are the same IRC
/// identity iff their folded forms are byte-equal.
pub fn fold_nick(nick: &str, cm: CaseMapping) -> String {
    fold_name(nick, cm)
}
