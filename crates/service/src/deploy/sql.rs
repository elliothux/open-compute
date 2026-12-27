//! SQLite-aware SQL statement splitting for D1 migrations in the unified deploy pipeline.

use open_compute_core::{ErrorCode, PlatformError};

/// SQLite-aware SQL statement splitter handling single-quoted strings (`''`), double-quoted
/// identifiers (`""`), backtick identifiers, bracket identifiers (`[...]`), line comments (`--`),
/// block comments (`/* ... */`), and `CREATE [TEMP|TEMPORARY] TRIGGER ... BEGIN ... END;`
/// compound statements (including nested `CASE ... END` expressions inside trigger bodies).
pub(crate) fn split_sql_statements(sql: &str) -> Result<Vec<String>, PlatformError> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0_usize;
    let mut i = 0_usize;
    let mut has_code = false;

    let mut trigger_header_tokens: Vec<String> = Vec::new();
    let mut saw_create_trigger = false;
    let mut trigger_depth = 0_usize;
    let mut case_depth = 0_usize;

    while i < bytes.len() {
        let b = bytes[i];

        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment: -- ... \n
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PlatformError::new(
                    ErrorCode::D1SqlInvalid,
                    "D1 migration contains an unterminated block comment",
                ));
            }
            continue;
        }

        // Quoted string or identifier
        if matches!(b, b'\'' | b'"' | b'`') {
            has_code = true;
            let quote = b;
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PlatformError::new(
                    ErrorCode::D1SqlInvalid,
                    "D1 migration contains an unterminated SQL string or identifier",
                ));
            }
            continue;
        }

        // Bracket identifier: [...]
        if b == b'[' {
            has_code = true;
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b']' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PlatformError::new(
                    ErrorCode::D1SqlInvalid,
                    "D1 migration contains an unterminated bracket identifier",
                ));
            }
            continue;
        }

        // Semicolon terminator
        if b == b';' {
            if trigger_depth == 0 {
                if has_code {
                    let stmt = sql[start..=i].trim();
                    if !stmt.is_empty() {
                        statements.push(stmt.to_owned());
                    }
                }
                start = i + 1;
                has_code = false;
                trigger_header_tokens.clear();
                saw_create_trigger = false;
            }
            i += 1;
            continue;
        }

        // SQL keyword / identifier word
        if b.is_ascii_alphabetic() || b == b'_' {
            has_code = true;
            let word_start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = sql[word_start..i].to_ascii_uppercase();
            if trigger_depth == 0 && !saw_create_trigger {
                if trigger_header_tokens.len() < 3 {
                    trigger_header_tokens.push(word.clone());
                }
                if trigger_header_tokens.as_slice() == ["CREATE", "TRIGGER"]
                    || trigger_header_tokens.as_slice() == ["CREATE", "TEMP", "TRIGGER"]
                    || trigger_header_tokens.as_slice() == ["CREATE", "TEMPORARY", "TRIGGER"]
                {
                    saw_create_trigger = true;
                }
            } else if saw_create_trigger && trigger_depth == 0 && word == "BEGIN" {
                trigger_depth = 1;
            } else if trigger_depth > 0 {
                if word == "CASE" {
                    case_depth += 1;
                } else if word == "END" {
                    if case_depth > 0 {
                        case_depth -= 1;
                    } else {
                        trigger_depth -= 1;
                    }
                }
            }
            continue;
        }

        has_code = true;
        i += 1;
    }

    if trigger_depth > 0 {
        return Err(PlatformError::new(
            ErrorCode::D1SqlInvalid,
            "D1 migration contains an unterminated CREATE TRIGGER BEGIN...END block",
        ));
    }
    if has_code {
        let tail = sql[start..].trim();
        if !tail.is_empty() {
            statements.push(format!("{tail}\n;"));
        }
    }
    Ok(statements)
}
