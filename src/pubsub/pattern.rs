//! Redis `stringmatchlen` 语义的非递归线性可控通配符匹配.

/// 按 Redis `glob` 规则匹配 `pattern` 与 `text` (非递归单 `*` 锚点回溯).
pub fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let mut p_idx = 0usize;
    let mut t_idx = 0usize;
    let mut star_pat: Option<usize> = None;
    let mut star_txt = 0usize;

    while t_idx < text.len() {
        if p_idx < pattern.len() && pattern[p_idx] == b'*' {
            while p_idx < pattern.len() && pattern[p_idx] == b'*' {
                p_idx += 1;
            }
            star_pat = Some(p_idx);
            star_txt = t_idx;
            continue;
        }
        if let Some(next_p) = match_single(pattern, p_idx, text[t_idx]) {
            p_idx = next_p;
            t_idx += 1;
            continue;
        }
        if let Some(sp) = star_pat {
            star_txt += 1;
            t_idx = star_txt;
            p_idx = sp;
            continue;
        }
        return false;
    }

    while p_idx < pattern.len() && pattern[p_idx] == b'*' {
        p_idx += 1;
    }
    p_idx == pattern.len()
}

fn match_single(pattern: &[u8], p_idx: usize, byte: u8) -> Option<usize> {
    let pat = *pattern.get(p_idx)?;
    match pat {
        b'?' => Some(p_idx + 1),
        b'\\' => pattern
            .get(p_idx + 1)
            .filter(|&&esc| esc == byte)
            .map(|_| p_idx + 2),
        b'[' => match_char_class(pattern, p_idx + 1, byte),
        other => (other == byte).then_some(p_idx + 1),
    }
}

fn match_char_class(pattern: &[u8], mut idx: usize, byte: u8) -> Option<usize> {
    let negate = pattern.get(idx).copied() == Some(b'^');
    if negate {
        idx += 1;
    }
    let mut matched = false;
    while idx < pattern.len() {
        if pattern[idx] == b']' {
            let hit = if negate { !matched } else { matched };
            return hit.then_some(idx + 1);
        }
        if pattern[idx] == b'\\' && idx + 1 < pattern.len() {
            matched |= pattern[idx + 1] == byte;
            idx += 2;
        } else if idx + 2 < pattern.len() && pattern[idx + 1] == b'-' && pattern[idx + 2] != b']' {
            let (lo, hi) = (pattern[idx], pattern[idx + 2]);
            matched |= byte >= lo && byte <= hi;
            idx += 3;
        } else {
            matched |= pattern[idx] == byte;
            idx += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_syntax_and_binary_bytes() {
        assert!(glob_match(b"*", b""));
        assert!(glob_match(b"*", b"abc"));
        assert!(glob_match(b"a?c", b"abc"));
        assert!(!glob_match(b"a?c", b"ac"));
        assert!(glob_match(b"h[ae]llo", b"hello"));
        assert!(!glob_match(b"h[ae]llo", b"hillo"));
        assert!(glob_match(b"h[^e]llo", b"hallo"));
        assert!(!glob_match(b"h[^e]llo", b"hello"));
        assert!(glob_match(b"h[a-c]llo", b"hbllo"));
        assert!(glob_match(b"a\\*b", b"a*b"));
        assert!(!glob_match(b"a\\*b", b"axb"));
        assert!(glob_match(b"ch:\x00:*", b"ch:\x00:123"));
    }

    #[test]
    fn glob_match_pathological_star_pattern_is_fast() {
        let mut pat = Vec::new();
        for _ in 0..32 {
            pat.extend_from_slice(b"a*");
        }
        pat.push(b'b');
        let text = vec![b'a'; 128];
        assert!(!glob_match(&pat, &text));
    }
}
