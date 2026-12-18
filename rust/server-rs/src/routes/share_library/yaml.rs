//! Self-contained YAML 1.2 frontmatter parser and serializer for template folders
//! (`shared/share-folder.ts`, `shared/package-format.ts`).
//!
//! Enforces `maxAliasCount: 0` (rejects YAML aliases) and round-trips all JSON values cleanly
//! matching `yaml`'s `stringify(value, { lineWidth: 0 })` layout.

use serde_json::{Map, Number, Value};

/// Parses a YAML document into a JSON `Value`, rejecting aliases (`maxAliasCount: 0`).
pub(super) fn parse_yaml(input: &str) -> Result<Value, String> {
    let lines: Vec<String> = input
        .strip_prefix('\u{FEFF}')
        .unwrap_or(input)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_owned)
        .collect();
    let mut parser = Parser { lines, pos: 0 };
    parser.skip_blank_and_comments();
    if parser.eof() {
        return Ok(Value::Null);
    }
    let val = parser.parse_block(0)?;
    parser.skip_blank_and_comments();
    if !parser.eof() {
        let rest = parser.cur().trim();
        if rest != "..." {
            return Err(format!(
                "unexpected trailing YAML at line {}",
                parser.pos + 1
            ));
        }
    }
    Ok(val)
}

struct Parser {
    lines: Vec<String>,
    pos: usize,
}

impl Parser {
    fn eof(&self) -> bool {
        self.pos >= self.lines.len()
    }

    fn cur(&self) -> &str {
        &self.lines[self.pos]
    }

    fn indent_of(line: &str) -> usize {
        line.bytes().take_while(|&b| b == b' ').count()
    }

    fn is_blank_or_comment(line: &str) -> bool {
        let t = line.trim_start_matches(' ');
        t.is_empty() || t.starts_with('#')
    }

    fn skip_blank_and_comments(&mut self) {
        while !self.eof() && Self::is_blank_or_comment(self.cur()) {
            self.pos += 1;
        }
    }

    fn parse_block(&mut self, min_indent: usize) -> Result<Value, String> {
        self.skip_blank_and_comments();
        if self.eof() {
            return Ok(Value::Null);
        }
        let line = self.cur().to_owned();
        let indent = Self::indent_of(&line);
        if indent < min_indent {
            return Ok(Value::Null);
        }
        let content = &line[indent..];
        if content.starts_with('\t') {
            return Err("tabs are not allowed for indentation in YAML".to_owned());
        }
        if content.starts_with('*') || content.starts_with('&') {
            return Err("YAML aliases and anchors are not allowed".to_owned());
        }
        if is_seq_item(content) {
            return self.parse_sequence(indent);
        }
        if (content.starts_with('{') || content.starts_with('['))
            && split_mapping_key(content)?.is_none()
        {
            return self.parse_flow_from_lines(indent);
        }
        if split_mapping_key(content)?.is_some() {
            return self.parse_mapping(indent);
        }
        self.pos += 1;
        parse_inline_scalar(content)
    }

    fn parse_sequence(&mut self, seq_indent: usize) -> Result<Value, String> {
        let mut items = Vec::new();
        while !self.eof() {
            self.skip_blank_and_comments();
            if self.eof() {
                break;
            }
            let line = self.cur().to_owned();
            let indent = Self::indent_of(&line);
            if indent < seq_indent {
                break;
            }
            if indent > seq_indent {
                return Err(format!("bad sequence indentation at line {}", self.pos + 1));
            }
            let content = &line[indent..];
            if !is_seq_item(content) {
                break;
            }
            let after_dash = &content[1..];
            let spaces_after = after_dash.bytes().take_while(|&b| b == b' ').count();
            let rest = &after_dash[spaces_after..];
            let rest_trimmed = strip_inline_comment(rest);
            let item_indent = seq_indent + 1 + spaces_after;

            if rest_trimmed.is_empty() {
                self.pos += 1;
                self.skip_blank_and_comments();
                if self.eof() || Self::indent_of(self.cur()) <= seq_indent {
                    items.push(Value::Null);
                } else {
                    items.push(self.parse_block(seq_indent + 1)?);
                }
            } else if is_block_scalar_header(rest_trimmed) {
                let header = rest_trimmed.to_owned();
                self.pos += 1;
                items.push(Value::String(self.parse_block_scalar(&header, seq_indent)?));
            } else if is_seq_item(rest) {
                // Nested compact sequence: `- - item`
                let synthetic = format!("{}{}", " ".repeat(item_indent), rest);
                self.lines[self.pos] = synthetic;
                items.push(self.parse_sequence(item_indent)?);
            } else if split_mapping_key(rest)?.is_some() {
                // Compact mapping inside sequence item: `- key: value`
                let synthetic = format!("{}{}", " ".repeat(item_indent), rest);
                self.lines[self.pos] = synthetic;
                items.push(self.parse_mapping(item_indent)?);
            } else if rest.starts_with('{') || rest.starts_with('[') {
                let synthetic = format!("{}{}", " ".repeat(item_indent), rest);
                self.lines[self.pos] = synthetic;
                items.push(self.parse_flow_from_lines(item_indent)?);
            } else {
                let val = self.parse_inline_or_multiline_scalar(rest, seq_indent)?;
                items.push(val);
            }
        }
        Ok(Value::Array(items))
    }

    fn parse_mapping(&mut self, map_indent: usize) -> Result<Value, String> {
        let mut map = Map::new();
        while !self.eof() {
            self.skip_blank_and_comments();
            if self.eof() {
                break;
            }
            let line = self.cur().to_owned();
            let indent = Self::indent_of(&line);
            if indent < map_indent {
                break;
            }
            if indent > map_indent {
                return Err(format!("bad mapping indentation at line {}", self.pos + 1));
            }
            let content = &line[indent..];
            let Some((key, rest)) = split_mapping_key(content)? else {
                break;
            };
            let rest_trimmed = strip_inline_comment(rest.trim_start_matches(' '));
            if rest_trimmed.is_empty() {
                self.pos += 1;
                self.skip_blank_and_comments();
                if self.eof() {
                    map.insert(key, Value::Null);
                } else {
                    let next_indent = Self::indent_of(self.cur());
                    let next_content = &self.cur()[next_indent..];
                    if next_indent > map_indent
                        || (next_indent == map_indent && is_seq_item(next_content))
                    {
                        let val = self.parse_block(next_indent)?;
                        map.insert(key, val);
                    } else {
                        map.insert(key, Value::Null);
                    }
                }
            } else if is_block_scalar_header(rest_trimmed) {
                let header = rest_trimmed.to_owned();
                self.pos += 1;
                let text = self.parse_block_scalar(&header, map_indent)?;
                map.insert(key, Value::String(text));
            } else if rest_trimmed.starts_with('{') || rest_trimmed.starts_with('[') {
                let val_start = rest.trim_start_matches(' ');
                let synthetic = format!("{}{}", " ".repeat(map_indent + 1), val_start);
                self.lines[self.pos] = synthetic;
                let val = self.parse_flow_from_lines(map_indent + 1)?;
                map.insert(key, val);
            } else {
                let val = self
                    .parse_inline_or_multiline_scalar(rest.trim_start_matches(' '), map_indent)?;
                map.insert(key, val);
            }
        }
        Ok(Value::Object(map))
    }

    fn parse_inline_or_multiline_scalar(
        &mut self,
        first_raw: &str,
        parent_indent: usize,
    ) -> Result<Value, String> {
        let first = first_raw.trim_start_matches(' ');
        if first.starts_with('*') || first.starts_with('&') {
            return Err("YAML aliases and anchors are not allowed".to_owned());
        }
        if first.starts_with('"') || first.starts_with('\'') {
            // Potentially multiline quoted string
            let mut combined = first.to_owned();
            self.pos += 1;
            loop {
                match parse_quoted_complete(&combined) {
                    Ok(Some(s)) => return Ok(Value::String(s)),
                    Ok(None) => {
                        if self.eof() {
                            return Err("unterminated quoted string in YAML".to_owned());
                        }
                        combined.push('\n');
                        combined.push_str(self.cur());
                        self.pos += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        // Plain scalar (possibly multiline if following lines are indented deeper than parent)
        let mut parts = vec![strip_inline_comment(first).trim_end().to_owned()];
        self.pos += 1;
        while !self.eof() {
            let next = self.cur();
            if next.trim().is_empty() {
                // Peek ahead to see if another indented plain line follows
                let mut look = self.pos + 1;
                while look < self.lines.len() && self.lines[look].trim().is_empty() {
                    look += 1;
                }
                if look < self.lines.len()
                    && Self::indent_of(&self.lines[look]) > parent_indent
                    && !Self::is_blank_or_comment(&self.lines[look])
                    && !is_seq_item(self.lines[look].trim_start_matches(' '))
                    && split_mapping_key(self.lines[look].trim_start_matches(' '))
                        .ok()
                        .flatten()
                        .is_none()
                {
                    parts.push(String::new());
                    self.pos += 1;
                    continue;
                }
                break;
            }
            let next_indent = Self::indent_of(next);
            let next_content = &next[next_indent..];
            if next_indent <= parent_indent
                || next_content.starts_with('#')
                || is_seq_item(next_content)
                || split_mapping_key(next_content)?.is_some()
            {
                break;
            }
            parts.push(strip_inline_comment(next_content).trim_end().to_owned());
            self.pos += 1;
        }
        let joined = fold_plain_lines(&parts);
        parse_plain_scalar(&joined)
    }

    fn parse_flow_from_lines(&mut self, _indent: usize) -> Result<Value, String> {
        let mut buf = String::new();
        while !self.eof() {
            let line = self.cur().trim();
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
            self.pos += 1;
            let mut flow = FlowParser::new(&buf);
            match flow.try_parse_complete() {
                FlowStatus::Complete(val) => return Ok(val),
                FlowStatus::Incomplete => continue,
                FlowStatus::Err(err) => return Err(err),
            }
        }
        Err("unterminated flow collection in YAML".to_owned())
    }

    fn parse_block_scalar(&mut self, header: &str, parent_indent: usize) -> Result<String, String> {
        let style = header.as_bytes()[0];
        let mut chomp = b' '; // default clip
        let mut explicit_indent: Option<usize> = None;
        for &b in &header.as_bytes()[1..] {
            match b {
                b'-' | b'+' => chomp = b,
                b'1'..=b'9' => explicit_indent = Some((b - b'0') as usize),
                b' ' | b'\t' => break,
                _ => return Err(format!("invalid block scalar header: {header}")),
            }
        }
        let mut raw_lines: Vec<String> = Vec::new();
        let mut block_indent: Option<usize> = explicit_indent.map(|n| parent_indent + n);

        while !self.eof() {
            let line = self.cur();
            if line.bytes().all(|b| b == b' ') {
                raw_lines.push(line.to_owned());
                self.pos += 1;
                continue;
            }
            let ind = Self::indent_of(line);
            let bi = match block_indent {
                Some(b) => b,
                None => {
                    if ind <= parent_indent {
                        break;
                    }
                    block_indent = Some(ind);
                    ind
                }
            };
            if ind < bi {
                break;
            }
            raw_lines.push(line.to_owned());
            self.pos += 1;
        }

        let bi = block_indent.unwrap_or(parent_indent + 1);
        let mut trailing_blanks = 0usize;
        while raw_lines
            .last()
            .is_some_and(|l| l.bytes().all(|b| b == b' ') && l.len() <= bi)
        {
            raw_lines.pop();
            trailing_blanks += 1;
        }
        let stripped: Vec<String> = raw_lines
            .into_iter()
            .map(|l| {
                if l.len() >= bi {
                    l[bi..].to_owned()
                } else {
                    String::new()
                }
            })
            .collect();

        let mut text = if stripped.is_empty() {
            String::new()
        } else if style == b'|' {
            stripped.join("\n")
        } else {
            fold_block_lines(&stripped)
        };

        if !stripped.is_empty() {
            match chomp {
                b'-' => {}
                b'+' => {
                    text.push('\n');
                    for _ in 0..trailing_blanks {
                        text.push('\n');
                    }
                }
                _ => text.push('\n'),
            }
        } else if chomp == b'+' {
            for _ in 0..trailing_blanks {
                text.push('\n');
            }
        }
        Ok(text)
    }
}

fn fold_plain_lines(parts: &[String]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < parts.len() {
        if i > 0 {
            if parts[i].is_empty() {
                let mut empties = 0;
                while i < parts.len() && parts[i].is_empty() {
                    empties += 1;
                    i += 1;
                }
                for _ in 0..empties {
                    out.push('\n');
                }
                if i < parts.len() {
                    out.push_str(&parts[i]);
                }
                i += 1;
                continue;
            }
            out.push(' ');
        }
        out.push_str(&parts[i]);
        i += 1;
    }
    out
}

fn fold_block_lines(lines: &[String]) -> String {
    let mut out = String::new();
    let mut prev_more_indented = false;
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        if line.is_empty() {
            let mut empties = 0;
            while i < lines.len() && lines[i].is_empty() {
                empties += 1;
                i += 1;
            }
            if !out.is_empty() && i < lines.len() {
                let next_more = lines[i].starts_with(' ') || lines[i].starts_with('\t');
                let newlines = if prev_more_indented || next_more {
                    empties + 1
                } else {
                    empties
                };
                for _ in 0..newlines {
                    out.push('\n');
                }
            }
            continue;
        }
        let more_indented = line.starts_with(' ') || line.starts_with('\t');
        if !out.is_empty() && !out.ends_with('\n') {
            if prev_more_indented || more_indented {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(line);
        prev_more_indented = more_indented;
        i += 1;
    }
    out
}

fn is_seq_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

fn is_block_scalar_header(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || (bytes[0] != b'|' && bytes[0] != b'>') {
        return false;
    }
    let mut saw_chomp = false;
    let mut saw_indent = false;
    for &b in &bytes[1..] {
        match b {
            b'-' | b'+' if !saw_chomp => saw_chomp = true,
            b'1'..=b'9' if !saw_indent => saw_indent = true,
            _ => return false,
        }
    }
    true
}

fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            if b == b'\'' {
                in_single = true;
            } else if b == b'"' {
                in_double = true;
            } else if b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
                return s[..i].trim_end();
            }
        }
        i += 1;
    }
    s.trim_end()
}

/// Splits a block mapping line `key: rest` -> `Ok(Some((key, rest)))`.
fn split_mapping_key(content: &str) -> Result<Option<(String, &str)>, String> {
    if content.is_empty() || content.starts_with('#') || is_seq_item(content) {
        return Ok(None);
    }
    let bytes = content.as_bytes();
    if bytes[0] == b'"' || bytes[0] == b'\'' {
        let (key, end) = match parse_quoted_prefix(content)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        let rest = &content[end..];
        let trimmed = rest.trim_start_matches(' ');
        if let Some(after_colon) = trimmed.strip_prefix(':')
            && (after_colon.is_empty()
                || after_colon.starts_with(' ')
                || after_colon.starts_with('\t'))
        {
            return Ok(Some((key, after_colon)));
        }
        return Ok(None);
    }
    if bytes[0] == b'{' || bytes[0] == b'[' {
        return Ok(None);
    }
    // Unquoted key: scan for `:` at end of line or followed by space/tab.
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':'
            && (i + 1 == bytes.len() || bytes[i + 1] == b' ' || bytes[i + 1] == b'\t')
        {
            let key = content[..i].trim_end().to_owned();
            if key.is_empty() {
                return Ok(None);
            }
            return Ok(Some((key, &content[i + 1..])));
        }
        if bytes[i] == b'#' && i > 0 && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            break;
        }
        i += 1;
    }
    Ok(None)
}

fn parse_quoted_complete(s: &str) -> Result<Option<String>, String> {
    let Some((val, end)) = parse_quoted_prefix(s)? else {
        return Ok(None);
    };
    let tail = strip_inline_comment(&s[end..]).trim();
    if !tail.is_empty() {
        return Err(format!(
            "unexpected trailing text after quoted string: {tail}"
        ));
    }
    Ok(Some(val))
}

/// Parses a single- or double-quoted YAML string starting at byte 0.
/// Returns `Ok(None)` if the closing quote has not been seen yet.
fn parse_quoted_prefix(s: &str) -> Result<Option<(String, usize)>, String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes[0] == b'\'' {
        let mut out = String::new();
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                return Ok(Some((out, i + 1)));
            }
            let ch = s[i..].chars().next().ok_or("invalid utf-8")?;
            out.push(ch);
            i += ch.len_utf8();
        }
        return Ok(None);
    }
    if bytes[0] == b'"' {
        let mut out = String::new();
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => return Ok(Some((out, i + 1))),
                b'\\' => {
                    i += 1;
                    if i >= bytes.len() {
                        return Ok(None);
                    }
                    match bytes[i] {
                        b'0' => {
                            out.push('\0');
                            i += 1;
                        }
                        b'a' => {
                            out.push('\x07');
                            i += 1;
                        }
                        b'b' => {
                            out.push('\x08');
                            i += 1;
                        }
                        b't' | b'\t' => {
                            out.push('\t');
                            i += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            i += 1;
                        }
                        b'v' => {
                            out.push('\x0b');
                            i += 1;
                        }
                        b'f' => {
                            out.push('\x0c');
                            i += 1;
                        }
                        b'r' => {
                            out.push('\r');
                            i += 1;
                        }
                        b'e' => {
                            out.push('\x1b');
                            i += 1;
                        }
                        b' ' => {
                            out.push(' ');
                            i += 1;
                        }
                        b'"' => {
                            out.push('"');
                            i += 1;
                        }
                        b'/' => {
                            out.push('/');
                            i += 1;
                        }
                        b'\\' => {
                            out.push('\\');
                            i += 1;
                        }
                        b'N' => {
                            out.push('\u{0085}');
                            i += 1;
                        }
                        b'_' => {
                            out.push('\u{00A0}');
                            i += 1;
                        }
                        b'L' => {
                            out.push('\u{2028}');
                            i += 1;
                        }
                        b'P' => {
                            out.push('\u{2029}');
                            i += 1;
                        }
                        b'x' => {
                            let (c, next) = parse_hex_escape(s, i + 1, 2)?;
                            out.push(c);
                            i = next;
                        }
                        b'u' => {
                            let (c, next) = parse_hex_escape(s, i + 1, 4)?;
                            out.push(c);
                            i = next;
                        }
                        b'U' => {
                            let (c, next) = parse_hex_escape(s, i + 1, 8)?;
                            out.push(c);
                            i = next;
                        }
                        b'\n' => {
                            i += 1;
                            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                                i += 1;
                            }
                        }
                        other => {
                            return Err(format!("unknown YAML escape \\{}", other as char));
                        }
                    }
                }
                _ => {
                    let ch = s[i..].chars().next().ok_or("invalid utf-8")?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
        return Ok(None);
    }
    Err("expected quoted string".to_owned())
}

fn parse_hex_escape(s: &str, start: usize, len: usize) -> Result<(char, usize), String> {
    let end = start + len;
    if end > s.len() {
        return Err("truncated unicode escape in YAML string".to_owned());
    }
    let hex = &s[start..end];
    let code =
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex escape \\u{hex} in YAML"))?;
    let ch = char::from_u32(code).ok_or_else(|| format!("invalid unicode scalar U+{code:X}"))?;
    Ok((ch, end))
}

fn parse_inline_scalar(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim_start_matches(' ');
    if trimmed.starts_with('*') || trimmed.starts_with('&') {
        return Err("YAML aliases and anchors are not allowed".to_owned());
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        return match parse_quoted_complete(trimmed)? {
            Some(s) => Ok(Value::String(s)),
            None => Err("unterminated quoted string in YAML".to_owned()),
        };
    }
    parse_plain_scalar(strip_inline_comment(trimmed))
}

fn parse_plain_scalar(s: &str) -> Result<Value, String> {
    let trimmed = s.trim();
    if trimmed.starts_with('*') || trimmed.starts_with('&') {
        return Err("YAML aliases and anchors are not allowed".to_owned());
    }
    match trimmed {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    // YAML 1.2 core schema integer / float
    if let Some(hex) = trimmed.strip_prefix("0x")
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(n) = i64::from_str_radix(hex, 16)
    {
        return Ok(Value::Number(n.into()));
    }
    if let Some(oct) = trimmed.strip_prefix("0o")
        && !oct.is_empty()
        && oct.bytes().all(|b| matches!(b, b'0'..=b'7'))
        && let Ok(n) = i64::from_str_radix(oct, 8)
    {
        return Ok(Value::Number(n.into()));
    }
    if is_yaml_int(trimmed)
        && let Ok(n) = trimmed.parse::<i64>()
    {
        return Ok(Value::Number(n.into()));
    }
    if is_yaml_float(trimmed)
        && let Ok(f) = trimmed.parse::<f64>()
        && f.is_finite()
        && let Some(num) = Number::from_f64(f)
    {
        return Ok(Value::Number(num));
    }
    Ok(Value::String(trimmed.to_owned()))
}

fn is_yaml_int(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    if s.len() > 1 && s.starts_with('0') {
        return false;
    }
    s.bytes().all(|b| b.is_ascii_digit())
}

fn is_yaml_float(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() || (!s.contains('.') && !s.contains('e') && !s.contains('E')) {
        return false;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    let mut saw_exp = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => saw_digit = true,
            b'.' if !saw_dot && !saw_exp => saw_dot = true,
            b'e' | b'E' if saw_digit && !saw_exp => {
                saw_exp = true;
                if i + 1 < bytes.len() && matches!(bytes[i + 1], b'+' | b'-') {
                    i += 1;
                }
                if i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_digit() {
                    return false;
                }
            }
            _ => return false,
        }
        i += 1;
    }
    saw_digit
}

enum FlowStatus {
    Complete(Value),
    Incomplete,
    Err(String),
}

struct FlowParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> FlowParser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn skip_ws(&mut self) {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() {
            match bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                b'#' => {
                    while self.pos < bytes.len() && bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn try_parse_complete(&mut self) -> FlowStatus {
        match self.parse_value() {
            Ok(val) => {
                self.skip_ws();
                if self.pos < self.src.len() {
                    FlowStatus::Err(format!(
                        "unexpected trailing YAML flow token: {}",
                        &self.src[self.pos..]
                    ))
                } else {
                    FlowStatus::Complete(val)
                }
            }
            Err(FlowErr::Eof) => FlowStatus::Incomplete,
            Err(FlowErr::Syntax(e)) => FlowStatus::Err(e),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Value, FlowErr> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(FlowErr::Eof);
        };
        match b {
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'"' | b'\'' => match parse_quoted_prefix(&self.src[self.pos..]) {
                Ok(Some((s, len))) => {
                    self.pos += len;
                    Ok(Value::String(s))
                }
                Ok(None) => Err(FlowErr::Eof),
                Err(e) => Err(FlowErr::Syntax(e)),
            },
            b'*' | b'&' => Err(FlowErr::Syntax(
                "YAML aliases and anchors are not allowed".to_owned(),
            )),
            _ => {
                let start = self.pos;
                let bytes = self.src.as_bytes();
                while self.pos < bytes.len() {
                    match bytes[self.pos] {
                        b',' | b']' | b'}' | b'\n' => break,
                        b':' if self.pos + 1 < bytes.len()
                            && matches!(
                                bytes[self.pos + 1],
                                b' ' | b'\t' | b'\n' | b',' | b']' | b'}'
                            ) =>
                        {
                            break;
                        }
                        _ => self.pos += 1,
                    }
                }
                let raw = &self.src[start..self.pos];
                parse_plain_scalar(raw).map_err(FlowErr::Syntax)
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, FlowErr> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => {}
            }
            let item = self.parse_value()?;
            items.push(item);
            self.skip_ws();
            match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                Some(other) => {
                    return Err(FlowErr::Syntax(format!(
                        "expected ',' or ']' in flow sequence, got '{}'",
                        other as char
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self) -> Result<Value, FlowErr> {
        self.pos += 1; // '{'
        let mut map = Map::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => {}
            }
            let key_val = self.parse_value()?;
            let key = match key_val {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => "null".to_owned(),
                _ => return Err(FlowErr::Syntax("complex YAML map key".to_owned())),
            };
            self.skip_ws();
            match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b':') => self.pos += 1,
                Some(other) => {
                    return Err(FlowErr::Syntax(format!(
                        "expected ':' in flow mapping, got '{}'",
                        other as char
                    )));
                }
            }
            self.skip_ws();
            let val = match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b',' | b'}') => Value::Null,
                _ => self.parse_value()?,
            };
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                None => return Err(FlowErr::Eof),
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                Some(other) => {
                    return Err(FlowErr::Syntax(format!(
                        "expected ',' or '}}' in flow mapping, got '{}'",
                        other as char
                    )));
                }
            }
        }
    }
}

enum FlowErr {
    Eof,
    Syntax(String),
}

/// Serializes a JSON `Value` to clean block YAML matching `yaml.stringify(value, { lineWidth: 0 })`.
pub(super) fn stringify_yaml(value: &Value) -> String {
    let mut out = String::new();
    write_yaml(&mut out, value, 0);
    out
}

fn write_yaml(out: &mut String, value: &Value, indent: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_yaml_string(out, s, indent),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            let pad = " ".repeat(indent);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                    out.push_str(&pad);
                }
                match item {
                    Value::Object(map) if !map.is_empty() => {
                        out.push_str("- ");
                        write_map_entries(out, map, indent + 2, true);
                    }
                    Value::Array(inner) if !inner.is_empty() => {
                        out.push_str("-\n");
                        out.push_str(&" ".repeat(indent + 2));
                        write_yaml(out, item, indent + 2);
                    }
                    _ => {
                        out.push_str("- ");
                        write_yaml(out, item, indent + 2);
                    }
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            write_map_entries(out, map, indent, false);
        }
    }
}

fn write_map_entries(
    out: &mut String,
    map: &Map<String, Value>,
    indent: usize,
    first_inline: bool,
) {
    let pad = " ".repeat(indent);
    for (i, (key, val)) in map.iter().enumerate() {
        if i > 0 {
            out.push('\n');
            out.push_str(&pad);
        } else if !first_inline && indent > 0 && out.ends_with('\n') {
            out.push_str(&pad);
        }
        write_yaml_key(out, key);
        match val {
            Value::Object(inner) if !inner.is_empty() => {
                out.push_str(":\n");
                out.push_str(&" ".repeat(indent + 2));
                write_map_entries(out, inner, indent + 2, true);
            }
            Value::Array(inner) if !inner.is_empty() => {
                out.push_str(":\n");
                out.push_str(&" ".repeat(indent + 2));
                write_yaml(out, val, indent + 2);
            }
            _ => {
                out.push_str(": ");
                write_yaml(out, val, indent + 2);
            }
        }
    }
}

fn write_yaml_key(out: &mut String, key: &str) {
    if is_safe_plain_key(key) {
        out.push_str(key);
    } else {
        out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\"")));
    }
}

fn is_safe_plain_key(s: &str) -> bool {
    !s.is_empty()
        && !is_yaml_reserved_word(s)
        && !is_yaml_int(s)
        && !is_yaml_float(s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !s.starts_with(['-', '.'])
}

fn write_yaml_string(out: &mut String, s: &str, indent: usize) {
    if s.contains('\n') && can_use_block_scalar(s) {
        let has_trailing_nl = s.ends_with('\n');
        let trimmed = s.strip_suffix('\n').unwrap_or(s);
        let extra_trailing_nl = has_trailing_nl && trimmed.ends_with('\n');
        let chomp = if !has_trailing_nl {
            "|-"
        } else if extra_trailing_nl {
            "|+"
        } else {
            "|"
        };
        out.push_str(chomp);
        let pad = " ".repeat(indent);
        let body = if has_trailing_nl { trimmed } else { s };
        for line in body.split('\n') {
            out.push('\n');
            if !line.is_empty() {
                out.push_str(&pad);
                out.push_str(line);
            }
        }
        return;
    }
    if is_safe_plain_string(s) {
        out.push_str(s);
    } else {
        out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")));
    }
}

fn can_use_block_scalar(s: &str) -> bool {
    !s.contains('\r')
        && !s.starts_with(' ')
        && !s.chars().any(|c| {
            let code = c as u32;
            (code < 0x20 && c != '\n' && c != '\t') || code == 0x7f
        })
}

fn is_safe_plain_string(s: &str) -> bool {
    if s.is_empty() || s.trim() != s {
        return false;
    }
    if is_yaml_reserved_word(s) || is_yaml_int(s) || is_yaml_float(s) {
        return false;
    }
    if s.starts_with("0x") || s.starts_with("0o") {
        return false;
    }
    let first = s.as_bytes()[0];
    if matches!(
        first,
        b'-' | b'?'
            | b':'
            | b','
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'#'
            | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'\''
            | b'"'
            | b'%'
            | b'@'
            | b'`'
    ) {
        return false;
    }
    if s.contains(": ") || s.contains(" #") || s.ends_with(':') || s.contains('\t') {
        return false;
    }
    if s.chars().any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f) {
        return false;
    }
    true
}

fn is_yaml_reserved_word(s: &str) -> bool {
    matches!(
        s,
        "~" | "null"
            | "Null"
            | "NULL"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | ".inf"
            | ".Inf"
            | ".INF"
            | "+.inf"
            | "+.Inf"
            | "+.INF"
            | "-.inf"
            | "-.Inf"
            | "-.INF"
            | ".nan"
            | ".NaN"
            | ".NAN"
    )
}
