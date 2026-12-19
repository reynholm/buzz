//! `messages send --mention-group`: a message mentions a group with a
//! `["g", <group id>]` tag and `@<handle>` in its text.

use uuid::Uuid;

/// Byte ranges of `content` where `@handle` reads as a mention of one of
/// `handles`: at a mention start outside code, in any case, and not
/// continued by more of a handle.
fn group_mention_ranges(content: &str, handles: &[&str]) -> Vec<(usize, usize, usize)> {
    mention_starts(content)
        .into_iter()
        .filter_map(|start| {
            let rest = &content[start + 1..];
            handles.iter().enumerate().find_map(|(which, handle)| {
                let len = ci_len(rest, handle)?;
                ends_cleanly(&rest[len..]).then_some((which, start, start + 1 + len))
            })
        })
        .collect()
}

/// `content` with `@handle` added at the end for each group it does not
/// mention yet, so every `g` tag shows in the text: on the last line, or on
/// a new line when the last line would hide it (a closing code fence). A
/// usage error when an added handle still would not show, as at the end of
/// an unclosed code block.
pub(super) fn with_group_handles(
    content: &str,
    groups: &[(String, Uuid)],
) -> Result<String, crate::error::CliError> {
    let handles: Vec<&str> = groups.iter().map(|(handle, _)| handle.as_str()).collect();
    let shown = |text: &str| -> Vec<usize> {
        group_mention_ranges(text, &handles)
            .into_iter()
            .map(|(which, _, _)| which)
            .collect()
    };
    let already = shown(content);
    let missing: Vec<&str> = handles
        .iter()
        .enumerate()
        .filter(|(which, _)| !already.contains(which))
        .map(|(_, handle)| *handle)
        .collect();
    if missing.is_empty() {
        return Ok(content.to_owned());
    }
    let added = missing
        .iter()
        .map(|handle| format!("@{handle}"))
        .collect::<Vec<_>>()
        .join(" ");
    let inline = if content.is_empty() || content.ends_with(char::is_whitespace) {
        format!("{content}{added}")
    } else {
        format!("{content} {added}")
    };
    // Every handle, not every occurrence: one may be written twice.
    let all_shown = |text: &str| {
        let now = shown(text);
        (0..handles.len()).all(|which| now.contains(&which))
    };
    if all_shown(&inline) {
        return Ok(inline);
    }
    let own_line = format!("{content}\n{added}");
    if all_shown(&own_line) {
        return Ok(own_line);
    }
    let handle = missing[0];
    Err(crate::error::CliError::Usage(format!(
        "@{handle} would not show as a mention at the end of the text; write @{handle} outside code"
    )))
}

/// `content` with each group mention blanked to `_` of the same byte
/// length, for reading the people it mentions: an `@handle` names the group,
/// not a member, so `@design Team` never tags a member named "Design Team".
/// Offsets and indentation stay put, and an `@` right after the blank still
/// follows a word character, so that `@` starts no mention.
pub(super) fn without_group_mentions(content: &str, groups: &[(String, Uuid)]) -> String {
    let handles: Vec<&str> = groups.iter().map(|(handle, _)| handle.as_str()).collect();
    let mut out = content.to_owned();
    for (_, start, end) in group_mention_ranges(content, &handles) {
        out.replace_range(start..end, &"_".repeat(end - start));
    }
    out
}

/// The `g` tags for `groups`.
pub(super) fn group_mention_tags(
    groups: &[(String, Uuid)],
) -> Result<Vec<nostr::Tag>, crate::error::CliError> {
    groups
        .iter()
        .map(|(_, id)| {
            buzz_sdk::group_mention_tag(*id)
                .map_err(|e| crate::error::CliError::Other(format!("group mention tag: {e}")))
        })
        .collect()
}

fn mention_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut links = LinkEnds::default();
    let mut offset = 0;
    while offset < text.len() {
        let end = protected_end(text, offset, &mut links);
        if end > offset {
            offset = end;
            continue;
        }
        if mention_start(text, offset) {
            starts.push(offset);
        }
        let Some(character) = text[offset..].chars().next() else {
            break;
        };
        offset += character.len_utf8();
    }
    starts
}

/// The bytes of `text` that spell `name` from its start in any case,
/// folding each character on both sides.
fn ci_len(text: &str, name: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    for n in name.chars() {
        let (_, t) = chars.next()?;
        if !t.to_lowercase().eq(n.to_lowercase()) {
            return None;
        }
    }
    Some(chars.next().map_or(text.len(), |(at, _)| at))
}

/// Whether a name ends cleanly before `rest`: not before a word character,
/// and for a username not before a hyphen or `.word` either.
fn ends_cleanly(rest: &str) -> bool {
    let mut chars = rest.chars();
    let next = chars.next();
    let continues = match next {
        Some('-') => true,
        Some('.') => chars.next().is_some_and(|c| word(c) || c == '-'),
        _ => false,
    };
    !next.is_some_and(word) && !continues
}

fn mention_start(text: &str, i: usize) -> bool {
    let before = text[..i].chars().next_back();
    text[i..].starts_with('@') && !before.is_some_and(|c| word(c) || matches!(c, '@' | '/' | '\\'))
}

/// `\p{L}\p{N}_`.
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The end of code, a link or a URL starting at `start`, or `start` itself.
fn protected_end(text: &str, start: usize, links: &mut LinkEnds) -> usize {
    let rest = &text[start..];
    if start == 0 || text[..start].ends_with('\n') {
        let line_end = text[start..].find('\n').map(|n| start + n);
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        if spaces >= 4 || (spaces <= 3 && rest[spaces..].starts_with('\t')) {
            return line_end.map_or(text.len(), |end| end + 1);
        }
        if spaces <= 3 {
            let body = &rest[spaces..];
            let fence_char = body.chars().next().filter(|c| matches!(c, '`' | '~'));
            if let Some(fence_char) = fence_char {
                let len = body.len() - body.trim_start_matches(fence_char).len();
                if len >= 3 {
                    let Some(line_end) = line_end else {
                        return text.len();
                    };
                    // Fences close only on a delimiter-only line with the
                    // same character and at least the opening length.
                    let mut offset = line_end + 1;
                    for line in text[line_end + 1..].split_inclusive('\n') {
                        let content = line.trim_end_matches('\n');
                        let trimmed = content.trim_end_matches('\r');
                        let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
                        let tail = &trimmed[indent..];
                        let run = tail.len() - tail.trim_start_matches(fence_char).len();
                        if indent <= 3
                            && run >= len
                            && tail[run..].trim_matches([' ', '\t']).is_empty()
                        {
                            return offset + content.len();
                        }
                        offset += line.len();
                    }
                    return text.len();
                }
            }
        }
    }
    let first = rest.chars().next();
    let boundary = start == 0
        || text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace() || matches!(c, '<' | '(' | '['));
    if !matches!(first, Some('`' | '~' | '[' | '!')) && !boundary {
        return start;
    }
    let ticks = rest.len() - rest.trim_start_matches('`').len();
    let tildes = rest.len() - rest.trim_start_matches('~').len();
    let span = if ticks > 0 {
        &rest[..ticks]
    } else if tildes >= 3 {
        &rest[..tildes]
    } else {
        ""
    };
    if !span.is_empty() {
        return text[start + span.len()..]
            .find(span)
            .map_or(text.len(), |n| start + span.len() + n + span.len());
    }
    if rest.starts_with('[') || rest.starts_with("![") {
        if let Some(end) = links.end(text, start) {
            return end;
        }
    }
    let scheme = ["mailto:", "nostr:"]
        .iter()
        .find(|s| {
            rest.get(..s.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(s))
        })
        .map(|s| s.len())
        .or_else(|| {
            let name = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
                .unwrap_or(rest.len());
            (name > 0
                && rest.starts_with(|c: char| c.is_ascii_alphabetic())
                && rest[name..].starts_with("://"))
            .then_some(name + 3)
        });
    let Some(scheme) = scheme else {
        return start;
    };
    let body = rest[scheme..]
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '`'))
        .unwrap_or(rest.len() - scheme);
    if body == 0 {
        start
    } else {
        start + scheme + body
    }
}

/// The end of the inline or reference link at an index (`[label](dest)` or
/// `[label][ref]`, also after `!`). A label ends at the first `]` on its line
/// and a destination at the first `)`. Each search keeps its last answer,
/// which also holds for a later index before that answer, so one scan of a
/// text in order stays linear in its length, also through a run of `[`.
#[derive(Default)]
struct LinkEnds {
    label: Search,
    reference: Search,
    destination: Search,
}

struct Search {
    from: usize,
    found: usize,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            from: usize::MAX,
            found: 0,
        }
    }
}

impl Search {
    /// The first `stop` or newline at or after `index`, else the text's end.
    fn next(&mut self, text: &str, index: usize, stop: char) -> usize {
        if index < self.from || index > self.found {
            self.found = text
                .get(index..)
                .and_then(|rest| rest.find([stop, '\n']))
                .map_or(text.len(), |n| index + n);
            self.from = index;
        }
        self.found
    }
}

impl LinkEnds {
    fn end(&mut self, text: &str, start: usize) -> Option<usize> {
        let opening = if text[start..].starts_with('!') { 2 } else { 1 };
        let label = self.label.next(text, start + opening, ']');
        if !text[label..].starts_with(']') {
            return None;
        }
        let after = &text[label + 1..];
        let (search, stop) = if after.starts_with('(') {
            (&mut self.destination, ')')
        } else if after.starts_with('[') {
            (&mut self.reference, ']')
        } else {
            return None;
        };
        let end = search.next(text, label + 2, stop);
        text[end..].starts_with(stop).then_some(end + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(handles: &[&str]) -> Vec<(String, Uuid)> {
        handles
            .iter()
            .map(|h| (h.to_string(), Uuid::new_v4()))
            .collect()
    }

    #[test]
    fn adds_only_the_handles_the_text_lacks() {
        let g = groups(&["design", "ops"]);
        let add = |text: &str| with_group_handles(text, &g).unwrap();
        assert_eq!(add("hi @Design!"), "hi @Design! @ops");
        // A handle written twice still leaves room to add another.
        assert_eq!(
            add("@design thanks; @design again"),
            "@design thanks; @design again @ops"
        );
        assert_eq!(add(""), "@design @ops");
        assert_eq!(add("ping\n"), "ping\n@design @ops");
        // Code, a longer handle and an email are not mentions.
        assert_eq!(
            add("`@design` @design-team a@ops"),
            "`@design` @design-team a@ops @design @ops"
        );
        // After a closing fence the handles go on a new line; inside an
        // unclosed code block they would not show.
        assert_eq!(add("```\ncode\n```"), "```\ncode\n```\n@design @ops");
        // The last line keeps its trailing spaces.
        assert_eq!(
            add("text\n\n    printf x  "),
            "text\n\n    printf x  \n@design @ops"
        );
        let error = with_group_handles("```\ncode", &g).unwrap_err();
        assert!(error.to_string().contains("outside code"), "{error}");
    }

    #[test]
    fn blanks_group_mentions_keeping_offsets() {
        let g = groups(&["design"]);
        let content = "@alice and @DESIGN, not @designers or `@design`";
        let masked = without_group_mentions(content, &g);
        assert_eq!(masked.len(), content.len());
        assert_eq!(masked, "@alice and _______, not @designers or `@design`");
        // An `@` right after the group still starts no mention, and a
        // longer name starting with the handle reads as the group. Blanking
        // keeps a list continuation's indentation, so it never reads as code.
        let masked = without_group_mentions("@design@alice @design Team", &g);
        assert_eq!(masked, "_______@alice _______ Team");
        assert_eq!(mention_starts(&masked), Vec::<usize>::new());
        assert_eq!(
            mention_starts("@design@alice"),
            vec![0],
            "the original reads only the group"
        );
    }
}
