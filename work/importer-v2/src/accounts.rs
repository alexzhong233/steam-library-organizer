//! Steam account identification.
//!
//! `accountFromSteamID` / `accountFromLoginUsers` in `accounts.go`, but with a
//! real KeyValues lexer: loginusers.vdf differs between Steam versions (most
//! notably `MostRecent` vs `AutoLogin` on macOS), so whitespace and key casing
//! must not decide whether a signed-in user can be identified.

use std::collections::BTreeMap;
use std::str::FromStr;

const STEAM_ID_BASE: u64 = 76_561_197_960_265_728;

/// Convert a SteamID64 into the numeric account id used for `userdata/<id>`.
pub fn account_from_steam_id(raw: &str) -> Result<String, String> {
    let n = u64::from_str(raw).map_err(|_| "Steam 登录账号无效".to_string())?;
    if n <= STEAM_ID_BASE || n - STEAM_ID_BASE > u32::MAX as u64 {
        return Err("Steam 登录账号无效".to_string());
    }
    Ok((n - STEAM_ID_BASE).to_string())
}

#[derive(Debug, Clone)]
enum Kv {
    Str(String),
    Obj(BTreeMap<String, Kv>),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Str(String),
    LBrace,
    RBrace,
    Other(char),
    Eof,
}

/// Minimal Valve KeyValues tokenizer: quoted strings (with escapes), braces,
/// whitespace and `//` / `/* */` comments. Anything else is yielded as `Other`
/// so the parser can report the same key/value errors as `text/scanner`.
struct Lexer {
    chars: Vec<char>,
    pos: usize,
    error: Option<String>,
}

impl Lexer {
    fn new(data: &str) -> Self {
        Self {
            chars: data.chars().collect(),
            pos: 0,
            error: None,
        }
    }

    fn fail(&mut self, msg: &str) {
        if self.error.is_none() {
            self.error = Some(format!("Steam 登录文件格式无效：{msg}"));
        }
    }

    fn next_token(&mut self) -> Token {
        loop {
            let Some(&c) = self.chars.get(self.pos) else {
                return Token::Eof;
            };
            if c.is_whitespace() {
                self.pos += 1;
                continue;
            }
            if c == '/' {
                match self.chars.get(self.pos + 1).copied() {
                    Some('/') => {
                        self.pos += 2;
                        while let Some(&ch) = self.chars.get(self.pos) {
                            self.pos += 1;
                            if ch == '\n' {
                                break;
                            }
                        }
                        continue;
                    }
                    Some('*') => {
                        self.pos += 2;
                        let mut closed = false;
                        while self.pos < self.chars.len() {
                            if self.chars[self.pos] == '*'
                                && self.chars.get(self.pos + 1) == Some(&'/')
                            {
                                self.pos += 2;
                                closed = true;
                                break;
                            }
                            self.pos += 1;
                        }
                        if !closed {
                            self.fail("注释未结束");
                        }
                        continue;
                    }
                    _ => {
                        self.pos += 1;
                        return Token::Other(c);
                    }
                }
            }
            match c {
                '"' => {
                    let start = self.pos;
                    self.pos += 1;
                    let mut closed = false;
                    while self.pos < self.chars.len() {
                        let ch = self.chars[self.pos];
                        self.pos += 1;
                        if ch == '\\' {
                            if self.pos < self.chars.len() {
                                self.pos += 1;
                            }
                            continue;
                        }
                        if ch == '"' {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        self.fail("字符串未结束");
                    }
                    return Token::Str(self.chars[start..self.pos].iter().collect());
                }
                '{' => {
                    self.pos += 1;
                    return Token::LBrace;
                }
                '}' => {
                    self.pos += 1;
                    return Token::RBrace;
                }
                _ => {
                    self.pos += 1;
                    return Token::Other(c);
                }
            }
        }
    }
}

fn read_hex(chars: &[char], i: &mut usize, digits: usize, end: usize) -> Result<u32, String> {
    if *i + digits > end {
        return Err("Steam 登录文件格式无效：无效转义".to_string());
    }
    let mut value = 0u32;
    for _ in 0..digits {
        let digit = chars[*i]
            .to_digit(16)
            .ok_or_else(|| "Steam 登录文件格式无效：无效转义".to_string())?;
        value = value * 16 + digit;
        *i += 1;
    }
    Ok(value)
}

/// Equivalent of `strconv.Unquote` for a double-quoted scanner token.
fn unquote(raw: &str) -> Result<String, String> {
    let chars: Vec<char> = raw.chars().collect();
    let invalid = || "Steam 登录文件格式无效：无效字符串".to_string();
    if chars.len() < 2 || chars[0] != '"' || *chars.last().ok_or_else(invalid)? != '"' {
        return Err(invalid());
    }
    let end = chars.len() - 1;
    let mut i = 1;
    let mut out = String::new();
    while i < end {
        let c = chars[i];
        i += 1;
        if c != '\\' {
            if c == '\n' || c == '\r' {
                return Err("Steam 登录文件格式无效：字符串未结束".to_string());
            }
            out.push(c);
            continue;
        }
        if i >= end {
            return Err("Steam 登录文件格式无效：无效转义".to_string());
        }
        let escape = chars[i];
        i += 1;
        match escape {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            '\'' => out.push('\''),
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{b}'),
            'x' => {
                let v = read_hex(&chars, &mut i, 2, end)?;
                out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
            }
            'u' | 'U' => {
                let digits = if escape == 'u' { 4 } else { 8 };
                let v = read_hex(&chars, &mut i, digits, end)?;
                out.push(
                    char::from_u32(v)
                        .ok_or_else(|| "Steam 登录文件格式无效：无效转义".to_string())?,
                );
            }
            '0'..='7' => {
                let mut v = escape.to_digit(8).unwrap_or(0);
                let mut count = 1;
                while count < 3 && i < end {
                    match chars[i].to_digit(8) {
                        Some(d) => {
                            v = v * 8 + d;
                            i += 1;
                            count += 1;
                        }
                        None => break,
                    }
                }
                out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
            }
            _ => return Err("Steam 登录文件格式无效：无效转义".to_string()),
        }
    }
    Ok(out)
}

fn parse_object(lexer: &mut Lexer, nested: bool) -> Result<Kv, String> {
    let mut out = BTreeMap::new();
    loop {
        match lexer.next_token() {
            Token::Eof => {
                if nested {
                    return Err("Steam 登录文件未结束".to_string());
                }
                return match lexer.error.take() {
                    Some(err) => Err(err),
                    None => Ok(Kv::Obj(out)),
                };
            }
            Token::RBrace if nested => {
                return match lexer.error.take() {
                    Some(err) => Err(err),
                    None => Ok(Kv::Obj(out)),
                };
            }
            Token::Str(raw) => {
                let key = unquote(&raw)?.to_lowercase();
                if out.contains_key(&key) {
                    return Err("Steam 登录文件键重复".to_string());
                }
                let value = match lexer.next_token() {
                    Token::LBrace => parse_object(lexer, true)?,
                    Token::Str(raw) => Kv::Str(unquote(&raw)?),
                    _ => return Err("Steam 登录文件值无效".to_string()),
                };
                out.insert(key, value);
            }
            _ => return Err("Steam 登录文件键无效".to_string()),
        }
    }
}

/// Identify the signed-in account from loginusers.vdf.
///
/// Candidate priority matches the Go implementation: unique `mostrecent`,
/// then unique `autologin`, then a single user overall. Multiple candidates
/// at any level are ambiguous and rejected rather than guessed.
pub fn account_from_login_users(data: &str) -> Result<String, String> {
    let mut lexer = Lexer::new(data);
    let Kv::Obj(root) = parse_object(&mut lexer, false)? else {
        return Err("Steam 登录文件没有账号列表".to_string());
    };
    let Some(Kv::Obj(users)) = root.get("users") else {
        return Err("Steam 登录文件没有账号列表".to_string());
    };

    let (mut all, mut recent, mut auto) = (Vec::new(), Vec::new(), Vec::new());
    for (id, raw) in users {
        let Kv::Obj(fields) = raw else {
            return Err("Steam 登录账号记录无效".to_string());
        };
        let account = account_from_steam_id(id)?;
        let is_one = |key: &str| matches!(fields.get(key), Some(Kv::Str(v)) if v == "1");
        if is_one("mostrecent") {
            recent.push(account.clone());
        }
        if is_one("autologin") {
            auto.push(account.clone());
        }
        all.push(account);
    }

    for candidates in [&recent, &auto, &all] {
        if candidates.len() == 1 {
            return Ok(candidates[0].clone());
        }
        if candidates.len() > 1 {
            return Err(
                "Steam 登录账号不唯一，无法确认当前账号；请在 Steam 登录目标账号后重试"
                    .to_string(),
            );
        }
    }
    Err("Steam 登录文件没有可识别的账号；请在 Steam 登录后重试".to_string())
}
