//! Classifies interactive shell prompts when `run_command` runs in yolo mode.
//!
//! Safe confirmation prompts (`[y/N]`, `(yes/no)`, `Press Enter`, etc.) get an
//! automatic reply, while prompts asking for passwords, passphrases, tokens or
//! other secrets are never answered and instead cause the command to stop.
use regex::Regex;
use std::sync::OnceLock;

/// Longest trimmed line considered a real interactive prompt.
const MAX_PROMPT_LEN: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Safe confirmation prompt: send this text (including trailing `\n`).
    Reply(&'static str),
    /// Sensitive prompt (password, token, OTP, etc.): stop without answering.
    BlockSecret,
}

/// Strips ANSI CSI/OSC escape sequences and resolves `\r` line overwrites.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final byte 0x40..=0x7e
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... BEL or ST (ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Two-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Returns the last non-empty visible line of `text`, after stripping ANSI
/// sequences and applying `\r` overwrites.
pub fn last_line(text: &str) -> Option<String> {
    let clean = strip_ansi(text);
    for raw in clean.rsplit('\n') {
        let visible = raw.rsplit('\r').find(|part| !part.trim().is_empty())?;
        let trimmed = visible.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn yes_no_full() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:\[\s*yes\s*/\s*no(?:\s*/[^\]]*)?\s*\]|\(\s*yes\s*/\s*no(?:\s*/[^\)]*)?\s*\))\s*[:\?]?\s*$|\b(?:type|enter)\s+['\x22]?yes['\x22]?(?:\b|$))",
        )
        .expect("valid yes/no regex")
    })
}

fn y_n_bracketed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:\[\s*y\s*/\s*n(?:\s*/[^\]]*)?\s*\]|\(\s*y\s*/\s*n(?:\s*/[^\)]*)?\s*\))\s*[:\?]?\s*$|(?:^|[\s,])y\s*/\s*n\s*[:\?]\s*$)",
        )
        .expect("valid y/n regex")
    })
}

fn secret_prompt() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:^|[^a-z0-9_])(?:password|passwd|passphrase|pin|otp|2fa|totp|mfa|token|api[ _-]?key|access[ _-]?key|secret(?:[ _-]?key)?|credential|auth[ _-]?code|verification[ _-]?code)(?:$|[^a-z0-9_])|비밀번호|암호|패스워드|토큰|인증\s*코드|시크릿)",
        )
        .expect("valid secret regex")
    })
}

fn confirm_question() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\b(?:do you want to (?:continue|proceed|overwrite|replace|install|remove|delete)|want to continue|ok to proceed|proceed|continue|are you sure|confirm|overwrite\b.*|replace\b.*|remove\b.*)\?\s*$|(?:계속|진행|덮어쓰|삭제|설치)(?:하시겠습니까|할까요)\?\s*$)",
        )
        .expect("valid confirm question regex")
    })
}

fn press_enter() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\b(?:press|hit)\s+(?:the\s+)?(?:enter|return|any\s+key)\b|\b(?:enter|return)\s+to\s+continue\b|계속하려면\s*(?:엔터|enter|아무\s*키)|엔터를\s*누르)",
        )
        .expect("valid press enter regex")
    })
}

/// Inspects recent command output and decides whether it is waiting on a known
/// confirmation prompt or a secret prompt.
pub fn classify(recent_output: &str) -> Option<Action> {
    let line = last_line(recent_output)?;
    if line.chars().count() > MAX_PROMPT_LEN {
        return None;
    }
    // Explicit yes/no choices (e.g. "Reset password? [y/N]") are confirmations,
    // not requests to enter a secret value.
    if yes_no_full().is_match(&line) {
        return Some(Action::Reply("yes\n"));
    }
    if y_n_bracketed().is_match(&line) {
        return Some(Action::Reply("y\n"));
    }
    // Block any prompt-shaped line asking for passwords, tokens, OTP, etc.
    if (line.ends_with(':') || line.ends_with('?')) && secret_prompt().is_match(&line) {
        return Some(Action::BlockSecret);
    }
    if confirm_question().is_match(&line) {
        return Some(Action::Reply("y\n"));
    }
    if press_enter().is_match(&line) {
        return Some(Action::Reply("\n"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_y_n_confirmations() {
        for prompt in [
            "Do you want to continue? [Y/n] ",
            "Proceed? [y/N]",
            "Overwrite file? (y/n)",
            "Install packages? (Y/N): ",
            "Replace? [y/n/a/q] ",
            "Continue? y/n?",
            "rm: remove regular empty file 'foo.txt'? ",
            "cp: overwrite 'bar.txt'? ",
            "Are you sure? ",
            "계속하시겠습니까? ",
            "진행할까요?",
            "Reset password file? [y/N] ",
        ] {
            assert_eq!(classify(prompt), Some(Action::Reply("y\n")), "{prompt}");
        }
    }

    #[test]
    fn classifies_full_yes_no_confirmations() {
        for prompt in [
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            "Continue? (yes/no) ",
            "Proceed? [yes/no]:",
            "Type 'yes' to continue: ",
        ] {
            assert_eq!(classify(prompt), Some(Action::Reply("yes\n")), "{prompt}");
        }
    }

    #[test]
    fn classifies_press_enter_prompts() {
        for prompt in [
            "Press ENTER to continue...",
            "Hit Return to proceed",
            "Press any key to continue",
            "계속하려면 엔터를 누르세요",
        ] {
            assert_eq!(classify(prompt), Some(Action::Reply("\n")), "{prompt}");
        }
    }

    #[test]
    fn blocks_secret_and_password_prompts() {
        for prompt in [
            "Password: ",
            "[sudo] password for hjhun: ",
            "Enter passphrase for key '/home/u/.ssh/id_ed25519': ",
            "GitHub token: ",
            "Enter API key: ",
            "Verification code: ",
            "2FA code? ",
            "PIN: ",
            "비밀번호: ",
            "인증 코드: ",
        ] {
            assert_eq!(classify(prompt), Some(Action::BlockSecret), "{prompt}");
        }
    }

    #[test]
    fn ignores_normal_logs_and_non_prompts() {
        for text in [
            "Compiling password v0.1.0",
            "test password_hash ... ok",
            "error: invalid password",
            "Done.",
            "",
            &format!("{} [y/N]", "a".repeat(300)),
        ] {
            assert_eq!(classify(text), None, "{text}");
        }
    }

    #[test]
    fn strips_ansi_and_carriage_returns() {
        assert_eq!(
            classify("\x1b[1;33mContinue? [y/N]\x1b[0m "),
            Some(Action::Reply("y\n"))
        );
        assert_eq!(
            classify("loading...\r\x1b[31mPassword:\x1b[0m "),
            Some(Action::BlockSecret)
        );
    }
}
