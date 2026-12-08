use agon_ez80_emulator::debugger::{DebugCmd, PauseReason, Reg16, Trigger};

#[derive(Debug)]
pub enum Cmd {
    Core(DebugCmd),
    UiHelp,
    UiExit,
    End,
}

type Tokens<'a> = std::iter::Peekable<std::vec::IntoIter<&'a str>>;

// trigger $40000 "hey" pause state
pub fn tokenize(line: &str) -> Vec<&str> {
    //line.split_whitespace().collect::<Vec<&str>>().into_iter()
    let mut l = line;
    let mut v: Vec<&str> = vec![];

    loop {
        let tok_start = match l.chars().position(|ch| !ch.is_whitespace()) {
            Some(p) => p,
            None => break,
        };

        let tok_end = {
            match l.chars().nth(tok_start).unwrap() {
                ':' => tok_start + 1,
                '"' => match l.chars().skip(tok_start + 1).position(|ch| ch == '"') {
                    Some(p) => tok_start + p + 2,
                    None => l.len(),
                },
                _ => {
                    match l
                        .chars()
                        .skip(tok_start)
                        .position(|ch| ch.is_whitespace() || ch == ':')
                    {
                        Some(p) => tok_start + p,
                        None => l.len(),
                    }
                }
            }
        };
        v.push(&l[tok_start..tok_end]);
        l = &l[tok_end..l.len()];
    }
    v
}

fn expect_end_of_cmd(tokens: &mut Tokens) -> Result<(), String> {
    match tokens.peek() {
        Some(&t) => {
            if t == ":" {
                Ok(())
            } else {
                Err(format!("Expected end of command but found '{}'", t))
            }
        }
        None => Ok(()),
    }
}

pub fn parse_cmd(tokens: &mut Tokens) -> Result<Vec<Cmd>, String> {
    let mut commands = vec![];

    while let Some(tok) = tokens.next() {
        let cmd = match str::to_lowercase(tok).as_str() {
            "triggers" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::ListTriggers)
            }
            "trigger" => {
                if let Some(addr) = parse_number(tokens) {
                    let mut actions = vec![];

                    // Reject invalid actions
                    for a in parse_cmd(tokens)? {
                        match a {
                            Cmd::Core(a @ DebugCmd::AddTrigger(_)) => {
                                return Err(format!("Invalid action to trigger: {:?}", a));
                            }
                            Cmd::Core(a) => {
                                actions.push(a);
                            }
                            a => {
                                return Err(format!("Invalid action to trigger: {:?}", a));
                            }
                        }
                    }
                    let trigger = DebugCmd::AddTrigger(Trigger {
                        address: addr,
                        once: false,
                        actions,
                    });
                    Cmd::Core(trigger)
                } else {
                    return Err(format!("trigger expects an address argument"));
                }
            }
            "pause" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::Pause(PauseReason::DebuggerRequested))
            }
            "help" => {
                expect_end_of_cmd(tokens)?;
                Cmd::UiHelp
            }
            "info" => {
                if tokens
                    .next()
                    .is_some_and(|s| s.to_lowercase() == "breakpoints")
                {
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::ListTriggers)
                } else {
                    return Err("Unknown info type".to_string());
                }
            }
            "delete" => {
                if let Some(addr) = parse_number(tokens) {
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::DeleteTrigger(addr))
                } else {
                    return Err(format!("delete expects an address argument"));
                }
            }
            "br" | "break" => {
                if let Some(addr) = parse_number(tokens) {
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::AddTrigger(Trigger {
                        address: addr,
                        once: false,
                        actions: vec![
                            DebugCmd::Pause(PauseReason::DebuggerBreakpoint),
                            DebugCmd::GetState,
                        ],
                    }))
                } else {
                    return Err(format!("break <address>"));
                }
            }
            "exit" => {
                expect_end_of_cmd(tokens)?;
                Cmd::UiExit
            }
            "n" | "next" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::StepOver)
            }
            "s" | "step" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::Step)
            }
            "trace" => {
                if parse_exact(tokens, "on") {
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::SetTrace(true))
                } else if parse_exact(tokens, "off") {
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::SetTrace(false))
                } else {
                    return Err(format!("expected 'on' or 'off'"));
                }
            }
            "registers" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::GetRegisters)
            }
            "mem" | "memory" => {
                let start_ = parse_number(tokens);
                if let Some(start) = start_ {
                    let len = parse_number(tokens).unwrap_or(16);
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::GetMemory { start, len })
                } else if parse_exact(tokens, "pc") {
                    let len = parse_number(tokens).unwrap_or(16);
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::GetMemoryAtPC { len })
                } else {
                    if let Some(reg) = parse_reg16(tokens) {
                        let len = parse_number(tokens).unwrap_or(16);
                        expect_end_of_cmd(tokens)?;
                        Cmd::Core(DebugCmd::GetMemoryAtReg { reg, len })
                    } else {
                        return Err(format!("mem <start> [len]"));
                    }
                }
            }
            "." | "state" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::GetState)
            }
            mode @ ("dis16" | "dis24" | "dis" | "disassemble") => {
                let adl = match mode {
                    "dis16" => Some(false),
                    "dis24" => Some(true),
                    _ => None,
                };
                let start = parse_number(tokens);
                if let Some(start) = start {
                    let end = parse_number(tokens).unwrap_or(start + 0x20);
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::Disassemble { adl, start, end })
                } else {
                    Cmd::Core(DebugCmd::DisassemblePc { adl })
                }
            }
            "c" | "continue" => {
                expect_end_of_cmd(tokens)?;
                Cmd::Core(DebugCmd::Continue)
            }
            _ => {
                if tok.chars().nth(0) == Some('"') {
                    // string token
                    expect_end_of_cmd(tokens)?;
                    Cmd::Core(DebugCmd::Message(tok.to_string()))
                } else {
                    return Err(format!("Unknown command: {}", tok));
                }
            }
        };
        commands.push(cmd);

        // Can have multiple commands separated by colon
        match tokens.next() {
            Some(":") => {}
            Some(t) => return Err(format!("Unexpected token: {}", t)),
            None => break,
        }
    }

    Ok(commands)
}

/** Case-insensitive */
fn parse_exact(tokens: &mut Tokens, expected: &str) -> bool {
    match tokens.peek() {
        Some(&s) if s.to_lowercase() == expected.to_lowercase() => {
            tokens.next();
            true
        }
        _ => false,
    }
}

fn parse_number(tokens: &mut Tokens) -> Option<u32> {
    if let Some(&s) = tokens.peek() {
        let num = if s.starts_with('&') || s.starts_with('$') {
            u32::from_str_radix(s.get(1..s.len()).unwrap_or(""), 16).ok()
        } else if s.starts_with("0x") {
            u32::from_str_radix(s.get(2..s.len()).unwrap_or(""), 16).ok()
        } else if s.ends_with('h') || s.ends_with('H') {
            u32::from_str_radix(s.get(0..s.len() - 1).unwrap_or(""), 16).ok()
        } else {
            u32::from_str_radix(s, 10).ok()
        };

        if num.is_some() {
            tokens.next();
        }
        num
    } else {
        None
    }
}

fn parse_reg16(tokens: &mut Tokens) -> Option<Reg16> {
    if let Some(&s) = tokens.peek() {
        let maybe_reg = match s.to_lowercase().as_str() {
            "bc" => Some(Reg16::BC),
            "de" => Some(Reg16::DE),
            "hl" => Some(Reg16::HL),
            "sp" => Some(Reg16::SP),
            "ix" => Some(Reg16::IX),
            "iy" => Some(Reg16::IY),
            _ => None,
        };

        if maybe_reg.is_some() {
            tokens.next();
        }

        maybe_reg
    } else {
        None
    }
}

#[test]
fn test_tokenize() {
    assert_eq!(tokenize("   hello  world "), ["hello", "world"]);
    assert_eq!(tokenize(" &40cafe foo \n bar "), ["&40cafe", "foo", "bar"]);
    assert_eq!(
        tokenize(" \"string literals!\" and other stuff."),
        ["\"string literals!\"", "and", "other", "stuff."]
    );
    assert_eq!(
        tokenize("\"hello\":command :cmd2"),
        ["\"hello\"", ":", "command", ":", "cmd2"]
    );
}
