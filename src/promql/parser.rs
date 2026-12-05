//! Analyse d'un sous-ensemble de PromQL : sélecteurs, intervalles, `offset`,
//! fonctions, agrégations avec `by` / `without`, opérateurs arithmétiques,
//! comparaisons (`bool`), opérations d'ensemble et correspondance `on` / `ignoring`.

use crate::labels::{MatchOp, Matcher, NAME};

#[derive(Debug, Clone)]
pub enum Expr {
    Number(f64),
    Selector(Selector),
    Call {
        func: String,
        args: Vec<Expr>,
    },
    Aggregate {
        op: AggOp,
        by: bool,
        labels: Vec<String>,
        param: Option<Box<Expr>>,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        return_bool: bool,
        matching: Option<(bool, Vec<String>)>,
    },
    Neg(Box<Expr>),
}

#[derive(Debug, Clone)]
pub struct Selector {
    pub name: Option<String>,
    pub matchers: Vec<Matcher>,
    pub range: Option<i64>,
    pub offset: i64,
}

impl Selector {
    /// Clé de cache : deux sélecteurs identiques partagent les mêmes données.
    pub fn key(&self) -> String {
        let m: Vec<String> = self.matchers.iter().map(|m| m.to_string()).collect();
        format!("{}|{}", m.join(","), self.offset)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggOp {
    Sum,
    Avg,
    Min,
    Max,
    Count,
    Stddev,
    Topk,
    Bottomk,
    Quantile,
}

impl AggOp {
    fn from_name(s: &str) -> Option<AggOp> {
        Some(match s {
            "sum" => AggOp::Sum,
            "avg" => AggOp::Avg,
            "min" => AggOp::Min,
            "max" => AggOp::Max,
            "count" => AggOp::Count,
            "stddev" => AggOp::Stddev,
            "topk" => AggOp::Topk,
            "bottomk" => AggOp::Bottomk,
            "quantile" => AggOp::Quantile,
            _ => return None,
        })
    }

    pub fn takes_param(self) -> bool {
        matches!(self, AggOp::Topk | AggOp::Bottomk | AggOp::Quantile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    And,
    Or,
    Unless,
}

impl BinOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::Ne | BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le
        )
    }

    pub fn is_set(self) -> bool {
        matches!(self, BinOp::And | BinOp::Or | BinOp::Unless)
    }

    fn precedence(self) -> u8 {
        match self {
            BinOp::Or => 1,
            BinOp::And | BinOp::Unless => 2,
            BinOp::Eq | BinOp::Ne | BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le => 3,
            BinOp::Add | BinOp::Sub => 4,
            BinOp::Mul | BinOp::Div | BinOp::Mod => 5,
            BinOp::Pow => 6,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Num(f64),
    Dur(i64),
    Str(String),
    Sym(&'static str),
    Eof,
}

const SYMBOLS: &[&str] = &[
    "=~", "!~", "!=", "==", ">=", "<=", "(", ")", "{", "}", "[", "]", ",", "=", "+", "-", "*", "/",
    "%", "^", ">", "<",
];

fn lex(src: &str) -> Result<Vec<(Tok, usize)>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        let tok = if c.is_ascii_digit()
            || (c == '.' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                // Exposant signé : 1e-3.
                if (chars[i] == 'e' || chars[i] == 'E')
                    && matches!(chars.get(i + 1), Some('-' | '+'))
                    && !chars[start..i].iter().any(|c| c.is_ascii_alphabetic())
                {
                    i += 1;
                }
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            if let Ok(n) = text.parse::<f64>() {
                Tok::Num(n)
            } else if let Ok(ms) = crate::util::parse_duration(&text) {
                Tok::Dur(ms)
            } else if let Some(hex) = text.strip_prefix("0x") {
                Tok::Num(
                    i64::from_str_radix(hex, 16).map_err(|_| format!("invalid number {text:?}"))?
                        as f64,
                )
            } else {
                return Err(format!(
                    "invalid number or duration {text:?} at position {}",
                    start + 1
                ));
            }
        } else if c.is_alphabetic() || c == '_' || c == ':' {
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == ':')
            {
                i += 1;
            }
            Tok::Ident(chars[start..i].iter().collect())
        } else if c == '"' || c == '\'' || c == '`' {
            i += 1;
            let mut s = String::new();
            loop {
                let Some(&ch) = chars.get(i) else {
                    return Err(format!("unterminated string at position {}", start + 1));
                };
                i += 1;
                if ch == c {
                    break;
                }
                if ch == '\\' && c != '`' {
                    let esc = *chars.get(i).ok_or("unterminated string")?;
                    i += 1;
                    s.push(match esc {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                } else {
                    s.push(ch);
                }
            }
            Tok::Str(s)
        } else {
            let rest: String = chars[i..chars.len().min(i + 2)].iter().collect();
            let sym = SYMBOLS
                .iter()
                .find(|s| rest.starts_with(**s))
                .ok_or_else(|| format!("unexpected character '{c}' at position {}", i + 1))?;
            i += sym.len();
            Tok::Sym(sym)
        };
        out.push((tok, start));
    }
    out.push((Tok::Eof, chars.len()));
    Ok(out)
}

pub fn parse(src: &str) -> Result<Expr, String> {
    let mut p = Parser {
        toks: lex(src)?,
        i: 0,
    };
    let e = p.expr(0)?;
    if p.peek() != &Tok::Eof {
        return Err(p.unexpected("end of query"));
    }
    Ok(e)
}

struct Parser {
    toks: Vec<(Tok, usize)>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.i].0
    }

    fn advance(&mut self) -> Tok {
        let t = self.toks[self.i].0.clone();
        if self.i < self.toks.len() - 1 {
            self.i += 1;
        }
        t
    }

    fn unexpected(&self, wanted: &str) -> String {
        let (tok, pos) = &self.toks[self.i];
        let found = match tok {
            Tok::Ident(s) => format!("'{s}'"),
            Tok::Num(n) => format!("number {n}"),
            Tok::Dur(_) => "a duration".into(),
            Tok::Str(s) => format!("string {s:?}"),
            Tok::Sym(s) => format!("'{s}'"),
            Tok::Eof => "end of query".into(),
        };
        format!("expected {wanted}, found {found} at position {}", pos + 1)
    }

    fn expect(&mut self, sym: &'static str) -> Result<(), String> {
        if self.peek() == &Tok::Sym(sym) {
            self.advance();
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{sym}'")))
        }
    }

    fn is_ident(&self, word: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == word)
    }

    fn binop(&self) -> Option<BinOp> {
        Some(match self.peek() {
            Tok::Sym("+") => BinOp::Add,
            Tok::Sym("-") => BinOp::Sub,
            Tok::Sym("*") => BinOp::Mul,
            Tok::Sym("/") => BinOp::Div,
            Tok::Sym("%") => BinOp::Mod,
            Tok::Sym("^") => BinOp::Pow,
            Tok::Sym("==") => BinOp::Eq,
            Tok::Sym("!=") => BinOp::Ne,
            Tok::Sym(">") => BinOp::Gt,
            Tok::Sym("<") => BinOp::Lt,
            Tok::Sym(">=") => BinOp::Ge,
            Tok::Sym("<=") => BinOp::Le,
            Tok::Ident(s) if s == "and" => BinOp::And,
            Tok::Ident(s) if s == "or" => BinOp::Or,
            Tok::Ident(s) if s == "unless" => BinOp::Unless,
            _ => return None,
        })
    }

    fn expr(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.unary()?;
        while let Some(op) = self.binop() {
            let prec = op.precedence();
            if prec < min_prec {
                break;
            }
            self.advance();
            let mut return_bool = false;
            if self.is_ident("bool") {
                if !op.is_comparison() {
                    return Err("'bool' only applies to comparison operators".into());
                }
                self.advance();
                return_bool = true;
            }
            let mut matching = None;
            if self.is_ident("on") || self.is_ident("ignoring") {
                let on = self.is_ident("on");
                self.advance();
                matching = Some((on, self.label_list()?));
            }
            if self.is_ident("group_left") || self.is_ident("group_right") {
                return Err("group_left / group_right are not supported".into());
            }
            // ^ est associatif à droite, les autres à gauche.
            let next = if op == BinOp::Pow { prec } else { prec + 1 };
            let rhs = self.expr(next)?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                return_bool,
                matching,
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Tok::Sym("-") => {
                self.advance();
                // -2^2 vaut -4 : le moins unaire lie moins fort que ^.
                let e = self.expr(BinOp::Pow.precedence())?;
                Ok(match e {
                    Expr::Number(n) => Expr::Number(-n),
                    e => Expr::Neg(Box::new(e)),
                })
            }
            Tok::Sym("+") => {
                self.advance();
                self.expr(BinOp::Pow.precedence())
            }
            _ => self.postfix(),
        }
    }

    fn postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.primary()?;
        loop {
            if self.peek() == &Tok::Sym("[") {
                self.advance();
                let Tok::Dur(range) = self.advance() else {
                    self.i -= 1;
                    return Err(self.unexpected("a duration like 5m"));
                };
                if self.peek() == &Tok::Sym(":") {
                    return Err("subqueries are not supported".into());
                }
                self.expect("]")?;
                match &mut e {
                    Expr::Selector(s) if s.range.is_none() => s.range = Some(range),
                    _ => return Err("a range [..] can only follow a metric selector".into()),
                }
            } else if self.is_ident("offset") {
                self.advance();
                let Tok::Dur(off) = self.advance() else {
                    self.i -= 1;
                    return Err(self.unexpected("a duration after 'offset'"));
                };
                match &mut e {
                    Expr::Selector(s) => s.offset = off,
                    _ => return Err("'offset' can only follow a metric selector".into()),
                }
            } else {
                return Ok(e);
            }
        }
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.peek().clone() {
            Tok::Num(n) => {
                self.advance();
                Ok(Expr::Number(n))
            }
            Tok::Sym("(") => {
                self.advance();
                let e = self.expr(0)?;
                self.expect(")")?;
                Ok(e)
            }
            Tok::Sym("{") => {
                let matchers = self.matchers()?;
                if !matchers.iter().any(|m| !m.matches("")) {
                    return Err("a selector needs at least one matcher that does not match the empty string".into());
                }
                Ok(Expr::Selector(Selector {
                    name: None,
                    matchers,
                    range: None,
                    offset: 0,
                }))
            }
            Tok::Ident(name) => {
                self.advance();
                if let Some(op) = AggOp::from_name(&name) {
                    if self.peek() == &Tok::Sym("(")
                        || self.is_ident("by")
                        || self.is_ident("without")
                    {
                        return self.aggregate(op);
                    }
                }
                match name.as_str() {
                    "Inf" | "inf" | "NaN" | "nan" if self.peek() != &Tok::Sym("{") => {
                        return Ok(Expr::Number(if name.eq_ignore_ascii_case("nan") {
                            f64::NAN
                        } else {
                            f64::INFINITY
                        }));
                    }
                    _ => {}
                }
                if self.peek() == &Tok::Sym("(") {
                    self.advance();
                    let mut args = Vec::new();
                    if self.peek() != &Tok::Sym(")") {
                        loop {
                            args.push(self.expr(0)?);
                            if self.peek() != &Tok::Sym(",") {
                                break;
                            }
                            self.advance();
                        }
                    }
                    self.expect(")")?;
                    return Ok(Expr::Call { func: name, args });
                }
                let mut matchers = vec![Matcher::eq(NAME, &name)];
                if self.peek() == &Tok::Sym("{") {
                    matchers.extend(self.matchers()?);
                }
                Ok(Expr::Selector(Selector {
                    name: Some(name),
                    matchers,
                    range: None,
                    offset: 0,
                }))
            }
            Tok::Str(_) => Err("string literals are not supported here".into()),
            _ => Err(self.unexpected("an expression")),
        }
    }

    fn matchers(&mut self) -> Result<Vec<Matcher>, String> {
        self.expect("{")?;
        let mut out = Vec::new();
        while self.peek() != &Tok::Sym("}") {
            let Tok::Ident(name) = self.advance() else {
                self.i -= 1;
                return Err(self.unexpected("a label name"));
            };
            let op = match self.advance() {
                Tok::Sym("=") => MatchOp::Eq,
                Tok::Sym("!=") => MatchOp::Ne,
                Tok::Sym("=~") => MatchOp::Re,
                Tok::Sym("!~") => MatchOp::NotRe,
                _ => {
                    self.i -= 1;
                    return Err(self.unexpected("=, !=, =~ or !~"));
                }
            };
            let Tok::Str(value) = self.advance() else {
                self.i -= 1;
                return Err(self.unexpected("a quoted label value"));
            };
            out.push(Matcher::new(&name, op, &value)?);
            if self.peek() == &Tok::Sym(",") {
                self.advance();
            } else if self.peek() != &Tok::Sym("}") {
                return Err(self.unexpected("',' or '}'"));
            }
        }
        self.advance();
        Ok(out)
    }

    fn label_list(&mut self) -> Result<Vec<String>, String> {
        self.expect("(")?;
        let mut out = Vec::new();
        while self.peek() != &Tok::Sym(")") {
            let Tok::Ident(name) = self.advance() else {
                self.i -= 1;
                return Err(self.unexpected("a label name"));
            };
            out.push(name);
            if self.peek() == &Tok::Sym(",") {
                self.advance();
            } else if self.peek() != &Tok::Sym(")") {
                return Err(self.unexpected("',' or ')'"));
            }
        }
        self.advance();
        Ok(out)
    }

    /// `sum by (a) (expr)` ou `sum(expr) by (a)` ; `topk(3, expr)`.
    fn aggregate(&mut self, op: AggOp) -> Result<Expr, String> {
        let mut grouping = None;
        if self.is_ident("by") || self.is_ident("without") {
            let by = self.is_ident("by");
            self.advance();
            grouping = Some((by, self.label_list()?));
        }
        self.expect("(")?;
        let param = if op.takes_param() {
            let p = self.expr(0)?;
            self.expect(",")?;
            Some(Box::new(p))
        } else {
            None
        };
        let expr = self.expr(0)?;
        self.expect(")")?;
        if grouping.is_none() && (self.is_ident("by") || self.is_ident("without")) {
            let by = self.is_ident("by");
            self.advance();
            grouping = Some((by, self.label_list()?));
        }
        let (by, labels) = grouping.unwrap_or((true, vec![]));
        Ok(Expr::Aggregate {
            op,
            by,
            labels,
            param,
            expr: Box::new(expr),
        })
    }
}

/// Plus grande fenêtre (intervalle + décalage) utilisée par une expression.
pub fn max_lookback(e: &Expr) -> i64 {
    match e {
        Expr::Number(_) => 0,
        Expr::Selector(s) => s.range.unwrap_or(0) + s.offset,
        Expr::Call { args, .. } => args.iter().map(max_lookback).max().unwrap_or(0),
        Expr::Aggregate { expr, param, .. } => {
            max_lookback(expr).max(param.as_deref().map_or(0, max_lookback))
        }
        Expr::Binary { lhs, rhs, .. } => max_lookback(lhs).max(max_lookback(rhs)),
        Expr::Neg(e) => max_lookback(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typical_queries() {
        for q in [
            "up",
            r#"http_requests_total{job="api", status=~"5.."}[5m]"#,
            "sum by (service) (rate(http_requests_total[1m]))",
            "sum(rate(x[1m])) without (instance)",
            "histogram_quantile(0.95, sum by (le) (rate(lat_bucket[5m])))",
            "topk(3, cpu)",
            "a / on(service) b > bool 0.5",
            "-x ^ 2 + 1e-3 * 0x10",
            "x offset 1h and y unless z or w",
            "{job=\"api\"}",
        ] {
            parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }

    #[test]
    fn precedence() {
        // 1 + 2 * 3 ^ 2 ^ 1 -> 1 + (2 * (3 ^ (2 ^ 1)))
        let Expr::Binary {
            op: BinOp::Add,
            rhs,
            ..
        } = parse("1 + 2 * 3 ^ 2 ^ 1").unwrap()
        else {
            panic!()
        };
        let Expr::Binary {
            op: BinOp::Mul,
            rhs,
            ..
        } = *rhs
        else {
            panic!()
        };
        let Expr::Binary {
            op: BinOp::Pow,
            rhs,
            ..
        } = *rhs
        else {
            panic!()
        };
        assert!(matches!(*rhs, Expr::Binary { op: BinOp::Pow, .. }));
    }

    #[test]
    fn errors_are_helpful() {
        assert_eq!(
            parse("rate(x[5])").unwrap_err(),
            "expected a duration like 5m, found number 5 at position 8"
        );
        assert!(parse("sum(x").unwrap_err().contains("expected ')'"));
        assert!(parse(r#"{job=~".*"}"#)
            .unwrap_err()
            .contains("empty string"));
        assert!(parse("x{job=api}")
            .unwrap_err()
            .contains("quoted label value"));
        assert!(parse("(x + y)[5m]")
            .unwrap_err()
            .contains("metric selector"));
    }
}
