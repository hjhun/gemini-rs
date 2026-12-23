#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Quit,
    Help,
    Model(Option<String>),
    Mode(&'static str),
    Verify(Option<String>),
    Usage,
    Diff,
    Undo,
    Review(Option<String>),
    Fix,
    Parallel(Option<String>),
    /// Sent to the agent, including slash commands gemini-rs does not know.
    Prompt(String),
    Empty,
}

pub fn parse(line: &str) -> Command {
    let line = line.trim();
    let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let argument = (!rest.trim().is_empty()).then(|| rest.trim().to_string());
    match name {
        "" => Command::Empty,
        "/quit" | "/exit" => Command::Quit,
        "/help" => Command::Help,
        "/model" => Command::Model(argument),
        "/plan" => Command::Mode("plan"),
        "/default" => Command::Mode("default"),
        "/auto-edit" => Command::Mode("auto-edit"),
        "/auto" => Command::Mode("auto"),
        "/verify" => Command::Verify(argument),
        "/usage" => Command::Usage,
        "/diff" => Command::Diff,
        "/undo" => Command::Undo,
        "/review" => Command::Review(argument),
        "/fix" => Command::Fix,
        "/parallel" => Command::Parallel(argument),
        _ => Command::Prompt(line.to_string()),
    }
}
