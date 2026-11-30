use super::expression::{Comparison, Expr, MAX_DEPTH, MAX_TERMS};
use crate::segments::Value;
use crate::{Error, Result};

const MAX_INPUT: usize = 32 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Name(String),
    Number(i32),
    Text(String),
    Operator(Comparison),
    Between,
    In,
    And,
    Or,
    Not,
    Is,
    Null,
    Open,
    Close,
    Comma,
    End,
}

pub(super) fn parse(input: &str) -> Result<Expr> {
    if input.len() > MAX_INPUT {
        return Err(Error::invalid("predicate exceeds length bound"));
    }
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        input: tokens.into_iter().peekable(),
    };
    let expr = parser.disjunction(0)?;
    if parser.take().1 != Token::End {
        return Err(Error::invalid("unexpected token after predicate"));
    }
    Ok(expr)
}

pub(super) fn parse_literal(input: &str) -> Result<Value> {
    if input.len() > MAX_INPUT {
        return Err(Error::invalid("literal exceeds length bound"));
    }
    let mut parser = Parser {
        input: tokenize(input)?.into_iter().peekable(),
    };
    let value = parser.literal()?;
    if parser.take().1 != Token::End {
        return Err(Error::invalid("unexpected token after literal"));
    }
    Ok(value)
}

fn tokenize(input: &str) -> Result<Vec<(usize, Token)>> {
    let mut tokens = Vec::new();
    let mut remaining = input;
    while !remaining.is_empty() {
        remaining = remaining.trim_start_matches(char::is_whitespace);
        let offset = input.len() - remaining.len();
        if remaining.is_empty() {
            break;
        }
        if tokens.len() >= MAX_TERMS * 3 {
            return Err(Error::invalid("predicate has too many tokens"));
        }
        let first = remaining.as_bytes()[0];
        let (length, token) = match first {
            b'(' => (1, Token::Open),
            b')' => (1, Token::Close),
            b',' => (1, Token::Comma),
            b'\'' => quoted(remaining).map_err(|err| location(offset, err))?,
            b'=' => (1, Token::Operator(Comparison::Eq)),
            b'<' if remaining.starts_with("<=") => (2, Token::Operator(Comparison::Le)),
            b'<' if remaining.starts_with("<>") => (2, Token::Operator(Comparison::Ne)),
            b'<' => (1, Token::Operator(Comparison::Lt)),
            b'>' if remaining.starts_with(">=") => (2, Token::Operator(Comparison::Ge)),
            b'>' => (1, Token::Operator(Comparison::Gt)),
            b'!' if remaining.starts_with("!=") => (2, Token::Operator(Comparison::Ne)),
            b'-' | b'+' | b'0'..=b'9' => number(remaining).map_err(|err| location(offset, err))?,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => identifier(remaining),
            _ => return Err(location(offset, "unexpected predicate character")),
        };
        tokens.push((offset, token));
        remaining = &remaining[length..];
    }
    tokens.push((input.len(), Token::End));
    Ok(tokens)
}

fn quoted(input: &str) -> std::result::Result<(usize, Token), &'static str> {
    let mut decoded = String::new();
    let mut chars = input[1..].char_indices().peekable();
    while let Some((offset, character)) = chars.next() {
        if character == '\'' {
            if chars.peek().is_some_and(|(_, next)| *next == '\'') {
                chars.next();
            } else {
                return Ok((offset + 2, Token::Text(decoded)));
            }
        }
        decoded.push(character);
    }
    Err("unterminated text literal")
}

fn number(input: &str) -> std::result::Result<(usize, Token), &'static str> {
    let sign = usize::from(input.starts_with(['-', '+']));
    let len = sign + input[sign..].bytes().take_while(u8::is_ascii_digit).count();
    let value = input[..len]
        .parse::<i32>()
        .map_err(|_| "expected a v1 integer")?;
    Ok((len, Token::Number(value)))
}

fn identifier(input: &str) -> (usize, Token) {
    let len = input
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    let word = &input[..len];
    let token = match word.to_ascii_uppercase().as_str() {
        "AND" => Token::And,
        "OR" => Token::Or,
        "NOT" => Token::Not,
        "IS" => Token::Is,
        "BETWEEN" => Token::Between,
        "IN" => Token::In,
        "NULL" => Token::Null,
        _ => Token::Name(word.to_owned()),
    };
    (len, token)
}

fn location(offset: usize, message: &str) -> Error {
    Error::invalid(format!("predicate byte {offset}: {message}"))
}

struct Parser {
    input: std::iter::Peekable<std::vec::IntoIter<(usize, Token)>>,
}

impl Parser {
    fn take(&mut self) -> (usize, Token) {
        self.input.next().unwrap_or((0, Token::End))
    }

    fn eat(&mut self, token: Token) -> bool {
        if self.input.peek().is_some_and(|(_, next)| *next == token) {
            self.take();
            true
        } else {
            false
        }
    }

    fn disjunction(&mut self, depth: usize) -> Result<Expr> {
        let mut tree = self.conjunction(depth)?;
        while self.eat(Token::Or) {
            tree = tree.or(self.conjunction(depth)?);
        }
        Ok(tree)
    }

    fn conjunction(&mut self, depth: usize) -> Result<Expr> {
        let mut tree = self.unary(depth)?;
        while self.eat(Token::And) {
            tree = tree.and(self.unary(depth)?);
        }
        Ok(tree)
    }

    fn unary(&mut self, depth: usize) -> Result<Expr> {
        if depth >= MAX_DEPTH {
            return Err(Error::invalid("predicate is nested too deeply"));
        }
        if self.eat(Token::Not) {
            return Ok(self.unary(depth + 1)?.negate());
        }
        if self.eat(Token::Open) {
            let expression = self.disjunction(depth + 1)?;
            let (offset, close) = self.take();
            if close != Token::Close {
                return Err(location(offset, "expected closing parenthesis"));
            }
            return Ok(expression);
        }
        self.condition()
    }

    fn condition(&mut self) -> Result<Expr> {
        let (offset, Token::Name(column)) = self.take() else {
            return Err(Error::invalid("expected a column in predicate"));
        };
        if self.eat(Token::Is) {
            let negate = self.eat(Token::Not);
            if !self.eat(Token::Null) {
                return Err(location(offset, "expected IS NULL or IS NOT NULL"));
            }
            let predicate = Expr::IsNull(column);
            return Ok(if negate {
                predicate.negate()
            } else {
                predicate
            });
        }
        if self.eat(Token::Between) {
            let lower = self.literal()?;
            if !self.eat(Token::And) {
                return Err(location(offset, "expected AND between bounds"));
            }
            let upper = self.literal()?;
            let minimum = Expr::Compare {
                column: column.clone(),
                op: Comparison::Ge,
                value: lower,
            };
            let maximum = Expr::Compare {
                column,
                op: Comparison::Le,
                value: upper,
            };
            return Ok(minimum.and(maximum));
        }
        let negate = self.eat(Token::Not);
        if self.eat(Token::In) {
            let (open_pos, open) = self.take();
            if open != Token::Open {
                return Err(location(open_pos, "expected parenthesized IN list"));
            }
            let mut values = Vec::new();
            loop {
                values.push(self.literal()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            if values.is_empty() {
                return Err(location(offset, "IN list must contain at least one literal"));
            }
            let (close_pos, close) = self.take();
            if close != Token::Close {
                return Err(location(close_pos, "expected closing parenthesis after IN list"));
            }
            return Ok(Expr::InList {
                column,
                values,
                negate,
            });
        }
        if negate {
            return Err(location(offset, "expected IN after NOT"));
        }
        let (_, Token::Operator(op)) = self.take() else {
            return Err(location(offset, "expected a comparison operator"));
        };
        let value = self.literal()?;
        Ok(Expr::Compare { column, op, value })
    }

    fn literal(&mut self) -> Result<Value> {
        let (literal_pos, token) = self.take();
        let literal = match token {
            Token::Number(number) => Value::Integer(number),
            Token::Text(text) => Value::Text(text),
            Token::Null => Value::Null,
            _ => {
                return Err(location(literal_pos, "expected a predicate literal"));
            }
        };
        Ok(literal)
    }
}
