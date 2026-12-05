//! Petit moteur d'expressions régulières pour les sélecteurs `=~` et `!~`.
//!
//! Compilation de Thompson vers un programme d'instructions, puis simulation de
//! l'automate sur l'ensemble des états actifs : le temps est linéaire en la longueur
//! du texte, sans retour arrière exponentiel. Comme dans PromQL, la correspondance
//! porte sur la chaîne entière (ancrage implicite).
//!
//! Syntaxe : littéraux, `.`, classes `[a-z]` `[^0-9]`, `\d \w \s`, groupes `( )` et
//! `(?: )`, alternatives `|`, quantificateurs `* + ?`.

#[derive(Debug, Clone)]
pub struct Regex {
    prog: Vec<Inst>,
    /// Motif sans métacaractère : simple comparaison de chaînes.
    literal: Option<String>,
}

#[derive(Debug, Clone)]
enum Inst {
    Class(Class),
    Split(usize, usize),
    Jmp(usize),
    Match,
}

#[derive(Debug, Clone)]
struct Class {
    ranges: Vec<(char, char)>,
    negated: bool,
}

impl Class {
    fn single(c: char) -> Self {
        Class {
            ranges: vec![(c, c)],
            negated: false,
        }
    }

    fn matches(&self, c: char) -> bool {
        self.ranges.iter().any(|&(a, b)| a <= c && c <= b) != self.negated
    }
}

#[derive(Debug)]
enum Node {
    Empty,
    Class(Class),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Star(Box<Node>),
    Plus(Box<Node>),
    Quest(Box<Node>),
}

impl Regex {
    pub fn new(pattern: &str) -> Result<Regex, String> {
        if !pattern.chars().any(|c| "\\.[]()|*+?^${}".contains(c)) {
            return Ok(Regex {
                prog: vec![],
                literal: Some(pattern.to_string()),
            });
        }
        let mut p = Parser {
            chars: pattern.chars().collect(),
            i: 0,
        };
        let node = p.alternation()?;
        if p.i < p.chars.len() {
            return Err(format!("unexpected '{}' in regex", p.chars[p.i]));
        }
        let mut prog = Vec::new();
        emit(&node, &mut prog);
        prog.push(Inst::Match);
        Ok(Regex {
            prog,
            literal: None,
        })
    }

    pub fn is_match(&self, text: &str) -> bool {
        if let Some(lit) = &self.literal {
            return lit == text;
        }
        let mut seen = vec![usize::MAX; self.prog.len()];
        let mut current = Vec::new();
        let mut next = Vec::new();
        self.add(&mut current, 0, &mut seen, 0);
        for (step, c) in text.chars().enumerate() {
            next.clear();
            for &pc in &current {
                if let Inst::Class(class) = &self.prog[pc] {
                    if class.matches(c) {
                        self.add(&mut next, pc + 1, &mut seen, step + 1);
                    }
                }
            }
            std::mem::swap(&mut current, &mut next);
            if current.is_empty() {
                return false;
            }
        }
        current
            .iter()
            .any(|&pc| matches!(self.prog[pc], Inst::Match))
    }

    /// Ajoute un état et sa fermeture par transitions vides.
    fn add(&self, list: &mut Vec<usize>, pc: usize, seen: &mut [usize], generation: usize) {
        if seen[pc] == generation {
            return;
        }
        seen[pc] = generation;
        match self.prog[pc] {
            Inst::Split(a, b) => {
                self.add(list, a, seen, generation);
                self.add(list, b, seen, generation);
            }
            Inst::Jmp(a) => self.add(list, a, seen, generation),
            _ => list.push(pc),
        }
    }
}

fn emit(node: &Node, prog: &mut Vec<Inst>) {
    match node {
        Node::Empty => {}
        Node::Class(c) => prog.push(Inst::Class(c.clone())),
        Node::Concat(nodes) => nodes.iter().for_each(|n| emit(n, prog)),
        Node::Alt(alts) => {
            let mut exits = Vec::new();
            for (i, alt) in alts.iter().enumerate() {
                if i + 1 < alts.len() {
                    let split = prog.len();
                    prog.push(Inst::Split(0, 0));
                    emit(alt, prog);
                    exits.push(prog.len());
                    prog.push(Inst::Jmp(0));
                    prog[split] = Inst::Split(split + 1, prog.len());
                } else {
                    emit(alt, prog);
                }
            }
            let end = prog.len();
            for e in exits {
                prog[e] = Inst::Jmp(end);
            }
        }
        Node::Star(inner) => {
            let split = prog.len();
            prog.push(Inst::Split(0, 0));
            emit(inner, prog);
            prog.push(Inst::Jmp(split));
            prog[split] = Inst::Split(split + 1, prog.len());
        }
        Node::Plus(inner) => {
            let start = prog.len();
            emit(inner, prog);
            prog.push(Inst::Split(start, prog.len() + 1));
        }
        Node::Quest(inner) => {
            let split = prog.len();
            prog.push(Inst::Split(0, 0));
            emit(inner, prog);
            prog[split] = Inst::Split(split + 1, prog.len());
        }
    }
}

struct Parser {
    chars: Vec<char>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }

    fn alternation(&mut self) -> Result<Node, String> {
        let mut alts = vec![self.concat()?];
        while self.peek() == Some('|') {
            self.i += 1;
            alts.push(self.concat()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            Node::Alt(alts)
        })
    }

    fn concat(&mut self) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            items.push(match self.peek() {
                Some('*') => {
                    self.i += 1;
                    Node::Star(Box::new(atom))
                }
                Some('+') => {
                    self.i += 1;
                    Node::Plus(Box::new(atom))
                }
                Some('?') => {
                    self.i += 1;
                    Node::Quest(Box::new(atom))
                }
                Some('{') => return Err("counted repetition {n,m} is not supported".into()),
                _ => atom,
            });
        }
        Ok(Node::Concat(items))
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.peek().unwrap();
        self.i += 1;
        Ok(match c {
            '(' => {
                if self.chars[self.i..].starts_with(&['?', ':']) {
                    self.i += 2;
                }
                let inner = self.alternation()?;
                if self.peek() != Some(')') {
                    return Err("missing ')' in regex".into());
                }
                self.i += 1;
                inner
            }
            // La correspondance est déjà ancrée aux deux bouts.
            '^' | '$' => Node::Empty,
            '.' => Node::Class(Class {
                ranges: vec![('\n', '\n')],
                negated: true,
            }),
            '[' => Node::Class(self.class()?),
            '\\' => Node::Class(self.escape()?),
            '*' | '+' | '?' => return Err(format!("nothing to repeat before '{c}'")),
            c => Node::Class(Class::single(c)),
        })
    }

    fn escape(&mut self) -> Result<Class, String> {
        let c = self.peek().ok_or("trailing backslash in regex")?;
        self.i += 1;
        let (ranges, negated) = match c {
            'd' => (vec![('0', '9')], false),
            'D' => (vec![('0', '9')], true),
            'w' => (vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')], false),
            'W' => (vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')], true),
            's' => (
                vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
                false,
            ),
            'S' => (
                vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
                true,
            ),
            'n' => (vec![('\n', '\n')], false),
            't' => (vec![('\t', '\t')], false),
            c => (vec![(c, c)], false),
        };
        Ok(Class { ranges, negated })
    }

    fn class(&mut self) -> Result<Class, String> {
        let mut class = Class {
            ranges: vec![],
            negated: false,
        };
        if self.peek() == Some('^') {
            class.negated = true;
            self.i += 1;
        }
        let mut first = true;
        loop {
            let c = self.peek().ok_or("missing ']' in regex")?;
            self.i += 1;
            if c == ']' && !first {
                return Ok(class);
            }
            first = false;
            let lo = if c == '\\' {
                let esc = self.escape()?;
                if esc.negated || esc.ranges.len() != 1 || esc.ranges[0].0 != esc.ranges[0].1 {
                    if esc.negated {
                        return Err("negated escapes are not supported inside [ ]".into());
                    }
                    class.ranges.extend(esc.ranges);
                    continue;
                }
                esc.ranges[0].0
            } else {
                c
            };
            if self.peek() == Some('-') && self.chars.get(self.i + 1).is_some_and(|&n| n != ']') {
                let hi = self.chars[self.i + 1];
                self.i += 2;
                if hi < lo {
                    return Err(format!("invalid range {lo}-{hi} in regex"));
                }
                class.ranges.push((lo, hi));
            } else {
                class.ranges.push((lo, lo));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Regex;

    fn m(p: &str, s: &str) -> bool {
        Regex::new(p).unwrap().is_match(s)
    }

    #[test]
    fn anchored_matching() {
        assert!(m("api", "api"));
        assert!(!m("api", "apis"));
        assert!(m("5..", "503"));
        assert!(!m("5..", "5034"));
        assert!(m("^get|post$", "post"));
    }

    #[test]
    fn classes_alternation_repetition() {
        assert!(Regex::new("[45][0-9]{2}").is_err());
        assert!(m("(get|post|put)_[a-z]+", "post_items"));
        assert!(!m("(get|post|put)_[a-z]+", "post_"));
        assert!(m("[^0-9]*", "abc"));
        assert!(!m("[^0-9]*", "ab1"));
        assert!(m(r"\d+\.\d*", "3.14"));
        assert!(m("a?b*c", "c"));
        assert!(m(".*-db", "orders-db"));
        assert!(m("(?:ab)+", "ababab"));
    }

    #[test]
    fn no_catastrophic_backtracking() {
        let text = "a".repeat(5000) + "b";
        assert!(!m("(a*)*c", &text));
    }

    #[test]
    fn errors() {
        assert!(Regex::new("(ab").is_err());
        assert!(Regex::new("[ab").is_err());
        assert!(Regex::new("*a").is_err());
    }
}
