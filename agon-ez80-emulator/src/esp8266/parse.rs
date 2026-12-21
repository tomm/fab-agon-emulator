//! Parsing of AT command lines.

#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Str(String),
    Int(i64),
    Empty,
}

impl Param {
    pub fn int(&self) -> Option<i64> {
        match self {
            Param::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Param::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum CmdKind {
    /// AT+X
    Exec,
    /// AT+X?
    Query,
    /// AT+X=?
    Test,
    /// AT+X=a,b,...
    Set(Vec<Param>),
}

#[derive(Debug, PartialEq)]
pub struct Command {
    /// Command name, including the leading '+' for extended commands
    /// ("+CIPSTART"), or the basic command ("" for plain AT, "E0", "E1").
    pub name: String,
    pub kind: CmdKind,
}

impl Command {
    /// The name without a _CUR or _DEF suffix.
    pub fn base_name(&self) -> &str {
        self.name
            .strip_suffix("_CUR")
            .or_else(|| self.name.strip_suffix("_DEF"))
            .unwrap_or(&self.name)
    }
}

/// Parse a command line, given without its leading "AT" and trailing CR LF.
pub fn parse_command(line: &[u8]) -> Result<Command, ()> {
    if line.first() != Some(&b'+') {
        // Basic command, eg ATE0
        if !line.iter().all(|c| c.is_ascii_alphanumeric()) {
            return Err(());
        }

        return Ok(Command {
            name: String::from_utf8_lossy(line).into_owned(),
            kind: CmdKind::Exec,
        });
    }

    let name_len = 1 + line[1..]
        .iter()
        .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || **c == b'_')
        .count();
    if name_len == 1 {
        return Err(());
    }
    let name = String::from_utf8_lossy(&line[..name_len]).into_owned();

    let kind = match &line[name_len..] {
        b"" => CmdKind::Exec,
        b"?" => CmdKind::Query,
        b"=?" => CmdKind::Test,
        [b'=', rest @ ..] => CmdKind::Set(parse_params(rest)?),
        _ => return Err(()),
    };

    Ok(Command { name, kind })
}

/// Parse comma separated parameters: integers, or double-quoted strings in
/// which a backslash escapes the next character.
fn parse_params(s: &[u8]) -> Result<Vec<Param>, ()> {
    let mut params = vec![];
    let mut i = 0;

    loop {
        if s.get(i) == Some(&b'"') {
            let mut value = vec![];
            i += 1;
            loop {
                match s.get(i) {
                    None => return Err(()),
                    Some(b'"') => break,
                    Some(b'\\') => {
                        value.push(*s.get(i + 1).ok_or(())?);
                        i += 2;
                    }
                    Some(c) => {
                        value.push(*c);
                        i += 1;
                    }
                }
            }
            i += 1;
            params.push(Param::Str(String::from_utf8_lossy(&value).into_owned()));
        } else {
            let end = s[i..]
                .iter()
                .position(|c| *c == b',')
                .map_or(s.len(), |p| i + p);
            let token = std::str::from_utf8(&s[i..end]).map_err(|_| ())?.trim();
            params.push(if token.is_empty() {
                Param::Empty
            } else {
                Param::Int(token.parse().map_err(|_| ())?)
            });
            i = end;
        }

        match s.get(i) {
            None => return Ok(params),
            Some(b',') => i += 1,
            Some(_) => return Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(params: Vec<Param>) -> CmdKind {
        CmdKind::Set(params)
    }

    #[test]
    fn command_forms() {
        assert_eq!(parse_command(b"").unwrap().name, "");
        assert_eq!(parse_command(b"E0").unwrap().name, "E0");
        assert_eq!(parse_command(b"+GMR").unwrap().kind, CmdKind::Exec);
        assert_eq!(parse_command(b"+CIPMUX?").unwrap().kind, CmdKind::Query);
        assert_eq!(parse_command(b"+CWMODE=?").unwrap().kind, CmdKind::Test);
        assert_eq!(
            parse_command(b"+CWMODE_DEF=1").unwrap(),
            Command {
                name: "+CWMODE_DEF".to_string(),
                kind: set(vec![Param::Int(1)])
            }
        );
        assert_eq!(
            parse_command(b"+CWMODE_DEF=1").unwrap().base_name(),
            "+CWMODE"
        );
    }

    #[test]
    fn params() {
        assert_eq!(
            parse_command(b"+CIPSTART=\"TCP\",\"example.com\",80")
                .unwrap()
                .kind,
            set(vec![
                Param::Str("TCP".into()),
                Param::Str("example.com".into()),
                Param::Int(80)
            ])
        );
        assert_eq!(
            parse_command(b"+CWJAP=\"a\\\"b,c\",\"\"").unwrap().kind,
            set(vec![Param::Str("a\"b,c".into()), Param::Str("".into())])
        );
        assert_eq!(
            parse_command(b"+X=1,,-2").unwrap().kind,
            set(vec![Param::Int(1), Param::Empty, Param::Int(-2)])
        );
    }

    #[test]
    fn malformed() {
        assert!(parse_command(b"+").is_err());
        assert!(parse_command(b"+X=\"unterminated").is_err());
        assert!(parse_command(b"+X=\"a\"b").is_err());
        assert!(parse_command(b"+X=abc").is_err());
        assert!(parse_command(b"+X junk").is_err());
        assert!(parse_command(b"E 0").is_err());
    }
}
