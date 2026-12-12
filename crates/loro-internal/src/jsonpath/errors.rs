use std::fmt;

#[derive(Debug)]
pub enum JSONPathErrorType {
    LexerError,
    SyntaxError,
    TypeError,
    NameError,
}

#[derive(Debug)]
pub struct JSONPathError {
    pub kind: JSONPathErrorType,
    pub msg: String,
}

impl JSONPathError {
    pub fn new(error: JSONPathErrorType, msg: String) -> Self {
        Self { kind: error, msg }
    }

    pub fn syntax(msg: String) -> Self {
        Self::new(JSONPathErrorType::SyntaxError, msg)
    }

    pub fn typ(msg: String) -> Self {
        Self::new(JSONPathErrorType::TypeError, msg)
    }

    pub fn name(msg: String) -> Self {
        Self::new(JSONPathErrorType::NameError, msg)
    }
}

impl fmt::Display for JSONPathErrorType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LexerError => "lexer error:",
            Self::SyntaxError => "syntax error:",
            Self::TypeError => "type error:",
            Self::NameError => "name error:",
        })
    }
}

impl std::error::Error for JSONPathError {}

impl fmt::Display for JSONPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}
