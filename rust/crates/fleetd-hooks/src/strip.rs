//! TypeScript to the JavaScript a rule host loads, by blanking the types: every byte of a type annotation, a type
//! declaration or an `import type` becomes a space (a line break stays), so the `.js` has the `.ts`'s line and column
//! numbers and no build step can change what a rule does. No crate and no node: one pass of a tokenizer and a small
//! type grammar.
//!
//! Ported from Gen3 `rust/crates/fleetd-rulehost/src/strip.rs`.
//!
//! Stripped: `import type ...;`, `export type ...;` and `export type {...}`, `type X = ...;`, `interface X {...}`, a `:`
//! annotation of a `const`/`let`/`var` binding, of a parameter (with its `?`) and of a function's or method's return,
//! the `<...>` type parameters of a `function`, `x as T`, `x satisfies T`, a postfix non-null `!`, and a `catch`
//! parameter's annotation.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Number,
    Str,
    Template,
    Regex,
    Punct,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

const MAX_TEMPLATE_DEPTH: usize = 64;

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    at: usize,
    toks: Vec<Tok>,
    depth: usize,
}

const PUNCTS: [&str; 30] = [
    "...", "===", "!==", "**=", "&&=", "||=", "??=", "=>", "==", "!=", "<=", "&&", "||", "??",
    "?.", "**", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<", "::", "#!", "@@",
];

/// A word after which a `/` begins a regular expression, not a division.
const BEFORE_REGEX: [&str; 13] = [
    "return",
    "typeof",
    "instanceof",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "case",
    "do",
    "else",
    "yield",
];

/// Statement words: `if (x) {` is not a method named `if`.
const KEYWORDS: [&str; 12] = [
    "if", "for", "while", "switch", "catch", "with", "function", "return", "typeof", "do", "else",
    "new",
];

fn is_ident_start(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

fn is_ident_part(c: char) -> bool {
    is_ident_start(c)
        || c.is_ascii_digit()
        || c == '\u{200c}'
        || c == '\u{200d}'
        || c.is_alphanumeric()
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Lexer<'a> {
        Lexer {
            src,
            bytes: src.as_bytes(),
            at: 0,
            toks: Vec::new(),
            depth: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.at..].chars().next()
    }

    fn text(&self, tok: &Tok) -> &'a str {
        &self.src[tok.start..tok.end]
    }

    fn regex_allowed(&self) -> bool {
        match self.toks.last() {
            None => true,
            Some(tok) => match tok.kind {
                Kind::Number | Kind::Str | Kind::Template | Kind::Regex => false,
                Kind::Ident => BEFORE_REGEX.contains(&self.text(tok)),
                Kind::Punct => !matches!(self.text(tok), ")" | "]" | "}"),
            },
        }
    }

    fn skip_space(&mut self) -> Result<(), String> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() || c == '\u{feff}' => self.at += c.len_utf8(),
                Some('/') if self.bytes.get(self.at + 1) == Some(&b'/') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' || c == '\r' || c == '\u{2028}' || c == '\u{2029}' {
                            break;
                        }
                        self.at += c.len_utf8();
                    }
                }
                Some('/') if self.bytes.get(self.at + 1) == Some(&b'*') => {
                    let close = self.src[self.at + 2..]
                        .find("*/")
                        .ok_or("a comment is never closed")?;
                    self.at += close + 4;
                }
                _ => return Ok(()),
            }
        }
    }

    fn string(&mut self, quote: char) -> Result<(), String> {
        self.at += 1;
        while let Some(c) = self.peek() {
            self.at += c.len_utf8();
            if c == '\\' {
                if let Some(next) = self.peek() {
                    self.at += next.len_utf8();
                }
            } else if c == quote {
                return Ok(());
            } else if c == '\n' {
                return Err("a string runs past the end of its line".to_string());
            }
        }
        Err("a string is never closed".to_string())
    }

    /// From a backtick to its closing one, past every `${ ... }` inside.
    fn template(&mut self) -> Result<(), String> {
        self.at += 1;
        while let Some(c) = self.peek() {
            match c {
                '\\' => {
                    self.at += 1;
                    if let Some(next) = self.peek() {
                        self.at += next.len_utf8();
                    }
                }
                '`' => {
                    self.at += 1;
                    return Ok(());
                }
                '$' if self.bytes.get(self.at + 1) == Some(&b'{') => {
                    if self.depth >= MAX_TEMPLATE_DEPTH {
                        return Err("template nesting is too deep".to_string());
                    }
                    self.at += 2;
                    let mut inner = Lexer {
                        src: self.src,
                        bytes: self.bytes,
                        at: self.at,
                        toks: Vec::new(),
                        depth: self.depth + 1,
                    };
                    let mut depth = 0usize;
                    loop {
                        inner.skip_space()?;
                        if inner.at >= inner.bytes.len() {
                            return Err("a template substitution is never closed".to_string());
                        }
                        if inner.bytes[inner.at] == b'}' && depth == 0 {
                            inner.at += 1;
                            break;
                        }
                        let tok = inner.one()?;
                        match inner.text(&tok) {
                            "{" => depth += 1,
                            "}" => depth -= 1,
                            _ => {}
                        }
                    }
                    self.at = inner.at;
                }
                _ => self.at += c.len_utf8(),
            }
        }
        Err("a template is never closed".to_string())
    }

    fn regex(&mut self) -> Result<(), String> {
        self.at += 1;
        let mut class = false;
        while let Some(c) = self.peek() {
            self.at += c.len_utf8();
            if c == '\\' {
                if let Some(next) = self.peek() {
                    self.at += next.len_utf8();
                }
            } else if c == '[' {
                class = true;
            } else if c == ']' {
                class = false;
            } else if c == '/' && !class {
                while let Some(flag) = self.peek().filter(|f| f.is_ascii_alphabetic()) {
                    self.at += flag.len_utf8();
                }
                return Ok(());
            } else if c == '\n' {
                return Err("a regular expression runs past the end of its line".to_string());
            }
        }
        Err("a regular expression is never closed".to_string())
    }

    /// One token from `self.at`, which is not space.
    fn one(&mut self) -> Result<Tok, String> {
        let start = self.at;
        let c = self.peek().ok_or("the end of the file")?;
        let kind = if is_ident_start(c)
            || c == '\\'
            || c == '#' && self.bytes.get(self.at + 1) != Some(&b'!')
        {
            self.at += c.len_utf8();
            while let Some(c) = self.peek().filter(|c| is_ident_part(*c)) {
                self.at += c.len_utf8();
            }
            Kind::Ident
        } else if c.is_ascii_digit()
            || c == '.' && self.bytes.get(self.at + 1).is_some_and(u8::is_ascii_digit)
        {
            while let Some(c) = self
                .peek()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_')
            {
                self.at += 1;
                if (c == 'e' || c == 'E') && matches!(self.peek(), Some('+' | '-')) {
                    self.at += 1;
                }
            }
            Kind::Number
        } else if c == '\'' || c == '"' {
            self.string(c)?;
            Kind::Str
        } else if c == '`' {
            self.template()?;
            Kind::Template
        } else if c == '/' && self.regex_allowed() {
            self.regex()?;
            Kind::Regex
        } else {
            let rest = &self.src[self.at..];
            let len = PUNCTS
                .iter()
                .find(|p| rest.starts_with(**p))
                .map_or(c.len_utf8(), |p| p.len());
            self.at += len;
            Kind::Punct
        };
        let tok = Tok {
            kind,
            start,
            end: self.at,
        };
        self.toks.push(tok);
        Ok(tok)
    }

    fn all(mut self) -> Result<Vec<Tok>, String> {
        loop {
            self.skip_space()?;
            if self.at >= self.bytes.len() {
                return Ok(self.toks);
            }
            self.one()?;
        }
    }
}

struct Strip<'a> {
    src: &'a str,
    toks: Vec<Tok>,
    blank: Vec<(usize, usize)>,
}

impl<'a> Strip<'a> {
    fn text(&self, at: usize) -> &'a str {
        self.toks
            .get(at)
            .map_or("", |tok| &self.src[tok.start..tok.end])
    }

    fn kind(&self, at: usize) -> Option<Kind> {
        self.toks.get(at).map(|tok| tok.kind)
    }

    fn is(&self, at: usize, text: &str) -> bool {
        self.text(at) == text
    }

    fn line_break_before(&self, at: usize) -> bool {
        match (
            at.checked_sub(1).and_then(|before| self.toks.get(before)),
            self.toks.get(at),
        ) {
            (Some(before), Some(tok)) => {
                self.src[before.end..tok.start].contains(['\n', '\r', '\u{2028}', '\u{2029}'])
            }
            _ => true,
        }
    }

    fn erase(&mut self, from: usize, to: usize) {
        if from < to {
            let (start, end) = (self.toks[from].start, self.toks[to - 1].end);
            self.blank.push((start, end));
        }
    }

    fn error(&self, at: usize, why: &str) -> String {
        let offset = self.toks.get(at).map_or(self.src.len(), |tok| tok.start);
        let line = self.src[..offset].matches('\n').count() + 1;
        let column = offset - self.src[..offset].rfind('\n').map_or(0, |n| n + 1) + 1;
        format!("{line}:{column}: {why}")
    }

    /// The index past the bracket that closes the one at `open`.
    fn close_of(&self, open: usize) -> Result<usize, String> {
        let mut depth = 0isize;
        let mut at = open;
        while at < self.toks.len() {
            match self.text(at) {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(at + 1);
                    }
                }
                _ => {}
            }
            at += 1;
        }
        Err(self.error(open, "a bracket is never closed"))
    }

    /// The index past `<...>` at `open`, counting only angle brackets inside it and skipping over any other pair.
    fn close_angle(&self, open: usize) -> Result<usize, String> {
        let mut depth = 0isize;
        let mut at = open;
        while at < self.toks.len() {
            match self.text(at) {
                "<" => depth += 1,
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(at + 1);
                    }
                }
                "(" | "[" | "{" => {
                    at = self.close_of(at)?;
                    continue;
                }
                ";" | ")" | "]" | "}" => break,
                _ => {}
            }
            at += 1;
        }
        Err(self.error(open, "type arguments are never closed"))
    }

    // ---- the type grammar ---------------------------------------------------------------------------------------

    /// The index past the type that starts at `at`.
    fn ty(&self, at: usize) -> Result<usize, String> {
        let mut at = at;
        if matches!(self.text(at), "|" | "&") {
            at += 1;
        }
        at = self.operand(at)?;
        while matches!(self.text(at), "|" | "&") {
            at = self.operand(at + 1)?;
        }
        if self.is(at, "extends") {
            return Err(self.error(
                at,
                "a conditional type is not read here: write it in a `type` declaration",
            ));
        }
        Ok(at)
    }

    fn operand(&self, at: usize) -> Result<usize, String> {
        let mut at = at;
        while matches!(self.text(at), "keyof" | "readonly" | "unique" | "infer")
            && self.kind(at + 1).is_some()
            && !matches!(
                self.text(at + 1),
                "," | ")" | "]" | "}" | ";" | "=" | ">" | "|" | "&"
            )
        {
            at += 1;
        }
        at = self.primary(at)?;
        // `T[]`, `T[K]`, on the same line.
        while self.is(at, "[") && !self.line_break_before(at) {
            at = if self.is(at + 1, "]") {
                at + 2
            } else {
                self.close_of(at)?
            };
        }
        Ok(at)
    }

    fn primary(&self, at: usize) -> Result<usize, String> {
        match (self.kind(at), self.text(at)) {
            (Some(Kind::Punct), "(") => {
                let after = self.close_of(at)?;
                if self.is(after, "=>") {
                    self.ty(after + 1)
                } else {
                    Ok(after)
                }
            }
            (Some(Kind::Punct), "{" | "[") => self.close_of(at),
            (Some(Kind::Punct), "<") => {
                let after = self.close_angle(at)?;
                self.primary(after)
            }
            (Some(Kind::Punct), "-") if self.kind(at + 1) == Some(Kind::Number) => Ok(at + 2),
            (Some(Kind::Str | Kind::Number | Kind::Template), _) => Ok(at + 1),
            (Some(Kind::Ident), "typeof") => self.entity(at + 1),
            (Some(Kind::Ident), "new") if self.is(at + 1, "(") => self.primary(at + 1),
            (Some(Kind::Ident), "asserts") if self.kind(at + 1) == Some(Kind::Ident) => {
                let at = at + 2;
                if self.is(at, "is") {
                    self.ty(at + 1)
                } else {
                    Ok(at)
                }
            }
            (Some(Kind::Ident), _) => {
                let mut at = self.entity(at)?;
                if self.is(at, "<") {
                    at = self.close_angle(at)?;
                }
                if self.is(at, "is") && self.kind(at + 1).is_some() && !self.line_break_before(at) {
                    return self.ty(at + 1);
                }
                Ok(at)
            }
            _ => Err(self.error(at, &format!("a type cannot start with {:?}", self.text(at)))),
        }
    }

    fn entity(&self, at: usize) -> Result<usize, String> {
        if self.kind(at) != Some(Kind::Ident) {
            return Err(self.error(at, "a type name was expected"));
        }
        let mut at = at + 1;
        while self.is(at, ".") && self.kind(at + 1) == Some(Kind::Ident) {
            at += 2;
        }
        Ok(at)
    }

    // ---- where types are --------------------------------------------------------------------------------------

    /// `: T` at `colon`, blanked; the index past it.
    fn annotation(&mut self, colon: usize) -> Result<usize, String> {
        let end = self.ty(colon + 1)?;
        self.erase(colon, end);
        Ok(end)
    }

    /// The index past an expression that ends at `,` or the closing bracket of the list it is in.
    fn skip_expression(&self, at: usize) -> Result<usize, String> {
        let mut at = at;
        while at < self.toks.len() {
            match self.text(at) {
                "(" | "[" | "{" => at = self.close_of(at)?,
                "," | ")" | "]" | "}" | ";" => return Ok(at),
                _ => at += 1,
            }
        }
        Ok(at)
    }

    /// A parameter list at `open`: each parameter's `?` and annotation blanked, defaults read past. The index past `)`.
    fn params(&mut self, open: usize) -> Result<usize, String> {
        let mut at = open + 1;
        loop {
            if self.is(at, ")") {
                return Ok(at + 1);
            }
            if self.is(at, "...") {
                at += 1;
            }
            match (self.kind(at), self.text(at)) {
                (Some(Kind::Ident), word) => {
                    if matches!(
                        word,
                        "public" | "private" | "protected" | "readonly" | "override"
                    ) && self.kind(at + 1) == Some(Kind::Ident)
                    {
                        return Err(self.error(at, "a parameter property is not erasable syntax"));
                    }
                    at += 1;
                }
                (Some(Kind::Punct), "{" | "[") => at = self.close_of(at)?,
                _ => {
                    return Err(self.error(
                        at,
                        &format!("a parameter cannot start with {:?}", self.text(at)),
                    ))
                }
            }
            if self.is(at, "?") {
                self.erase(at, at + 1);
                at += 1;
            }
            if self.is(at, ":") {
                at = self.annotation(at)?;
            }
            if self.is(at, "=") {
                at = self.skip_expression(at + 1)?;
            }
            if self.is(at, ",") {
                at += 1;
                continue;
            }
            if self.is(at, ")") {
                return Ok(at + 1);
            }
            return Err(self.error(
                at,
                &format!("{:?} where a parameter list goes on", self.text(at)),
            ));
        }
    }

    /// After a function's or method's `)`: its return annotation, blanked. The index of its body's `{`.
    fn return_type(&mut self, after: usize) -> Result<usize, String> {
        if self.is(after, ":") {
            let end = self.annotation(after)?;
            if !self.is(end, "{") {
                return Err(self.error(
                    end,
                    "a return type is not followed by the function's body",
                ));
            }
            return Ok(end);
        }
        Ok(after)
    }

    fn statement_start(&self, at: usize) -> bool {
        at == 0 || matches!(self.text(at - 1), ";" | "{" | "}") || self.line_break_before(at)
    }

    /// The index past the end of a declaration that ends at `;` or at the end of its line.
    fn end_of_declaration(&self, end: usize) -> usize {
        if self.is(end, ";") {
            end + 1
        } else {
            end
        }
    }

    fn expression_end(&self, at: usize) -> bool {
        match self.kind(at) {
            Some(Kind::Ident) => {
                !BEFORE_REGEX.contains(&self.text(at))
                    && !matches!(self.text(at), "return" | "export" | "const" | "let" | "var")
            }
            Some(Kind::Number | Kind::Str | Kind::Template | Kind::Regex) => true,
            Some(Kind::Punct) => matches!(self.text(at), ")" | "]" | "}"),
            None => false,
        }
    }

    fn run(&mut self) -> Result<(), String> {
        let (mut at, mut depth, mut var_depth): (usize, isize, Option<isize>) = (0, 0, None);
        while at < self.toks.len() {
            let word = self.text(at);
            let ident = self.kind(at) == Some(Kind::Ident);
            if ident && self.statement_start(at) {
                let (lead, rest) = if word == "export" {
                    (at, at + 1)
                } else {
                    (at, at)
                };
                match self.text(rest) {
                    "enum" | "namespace" | "declare" | "abstract"
                        if self.kind(rest + 1) == Some(Kind::Ident) =>
                    {
                        return Err(self.error(
                            rest,
                            &format!("`{}` is not erasable syntax", self.text(rest)),
                        ));
                    }
                    "module"
                        if matches!(self.kind(rest + 1), Some(Kind::Ident | Kind::Str))
                            && self.is(rest + 2, "{") =>
                    {
                        return Err(
                            self.error(rest, "a module declaration is not erasable syntax")
                        );
                    }
                    "import" if self.is(rest + 1, "type") && word != "export" => {
                        let end = self.toks[rest..]
                            .iter()
                            .position(|tok| &self.src[tok.start..tok.end] == ";")
                            .map(|n| rest + n + 1);
                        let end =
                            end.ok_or_else(|| self.error(rest, "an `import type` has no `;`"))?;
                        self.erase(lead, end);
                        at = end;
                        continue;
                    }
                    "type" if word == "export" && self.is(rest + 1, "{") => {
                        let mut end = self.close_of(rest + 1)?;
                        if self.is(end, "from") {
                            end += 2;
                        }
                        let end = self.end_of_declaration(end);
                        self.erase(lead, end);
                        at = end;
                        continue;
                    }
                    "type"
                        if self.kind(rest + 1) == Some(Kind::Ident)
                            && matches!(self.text(rest + 2), "=" | "<") =>
                    {
                        let mut eq = rest + 2;
                        if self.is(eq, "<") {
                            eq = self.close_angle(eq)?;
                        }
                        if !self.is(eq, "=") {
                            return Err(self.error(eq, "a type declaration without `=`"));
                        }
                        let end = self.end_of_declaration(self.ty(eq + 1)?);
                        self.erase(lead, end);
                        at = end;
                        continue;
                    }
                    "interface" if self.kind(rest + 1) == Some(Kind::Ident) => {
                        let mut body = rest + 2;
                        while body < self.toks.len() && !self.is(body, "{") {
                            body = if self.is(body, "<") {
                                self.close_angle(body)?
                            } else {
                                body + 1
                            };
                        }
                        let end = self.close_of(body)?;
                        self.erase(lead, end);
                        at = end;
                        continue;
                    }
                    _ => {}
                }
            }
            if self.is(at, "@") && self.kind(at + 1) == Some(Kind::Ident) {
                return Err(self.error(at, "a decorator is not erasable syntax"));
            }
            if var_depth == Some(depth)
                && (self.is(at, ";")
                    || (ident && matches!(word, "in" | "of"))
                    || (self.line_break_before(at) && at > 0 && self.expression_end(at - 1) && !matches!(word, "," | "." | "?" | ":" | "as" | "satisfies")))
            {
                var_depth = None;
            }
            if (ident && matches!(word, "const" | "let" | "var")) || (var_depth == Some(depth) && self.is(at, ",")) {
                if ident { var_depth = Some(depth); }
                let mut name = at + 1;
                name = match (self.kind(name), self.text(name)) {
                    (Some(Kind::Ident), _) => name + 1,
                    (Some(Kind::Punct), "{" | "[") => self.close_of(name)?,
                    _ => name,
                };
                if self.is(name, "!") && self.is(name + 1, ":") {
                    self.erase(name, name + 1);
                    name += 1;
                }
                if self.is(name, ":") {
                    at = self.annotation(name)?;
                    continue;
                }
                at = name;
                continue;
            }
            if ident && word == "function" {
                let mut next = at + 1;
                if self.is(next, "*") {
                    next += 1;
                }
                if self.kind(next) == Some(Kind::Ident) {
                    next += 1;
                }
                if self.is(next, "<") {
                    let end = self.close_angle(next)?;
                    self.erase(next, end);
                    next = end;
                }
                if !self.is(next, "(") {
                    return Err(self.error(next, "a function without its parameter list"));
                }
                let after = self.params(next)?;
                at = self.return_type(after)?;
                continue;
            }
            if ident && word == "catch" && self.is(at + 1, "(") {
                let after = self.params(at + 1)?;
                at = after;
                continue;
            }
            if ident
                && !KEYWORDS.contains(&word)
                && self.is(at + 1, "(")
                && at > 0
                && matches!(
                    self.text(at - 1),
                    "{" | "," | "}" | ";" | "get" | "set" | "async" | "static"
                )
            {
                let close = self.close_of(at + 1)?;
                if self.is(close, "{") || self.is(close, ":") {
                    let after = self.params(at + 1)?;
                    at = self.return_type(after)?;
                    continue;
                }
            }
            if self.is(at, "(")
                && !(at > 0 && (self.expression_end(at - 1) && !matches!(self.text(at - 1), "}")))
            {
                let close = self.close_of(at)?;
                let arrow = if self.is(close, "=>") {
                    true
                } else if self.is(close, ":") {
                    self.ty(close + 1)
                        .map(|end| self.is(end, "=>"))
                        .unwrap_or(false)
                } else {
                    false
                };
                if arrow {
                    let after = self.params(at)?;
                    if self.is(after, ":") {
                        self.annotation(after)?;
                    }
                    depth += 1;
                    at += 1;
                    continue;
                }
            }
            if ident
                && matches!(word, "as" | "satisfies")
                && at > 0
                && self.expression_end(at - 1)
                && !self.line_break_before(at)
                && !matches!(self.text(at + 1), ":" | "," | ")" | "=" | ";" | "(")
            {
                let end = self.ty(at + 1)?;
                self.erase(at, end);
                at = end;
                continue;
            }
            if self.is(at, "!")
                && at > 0
                && self.expression_end(at - 1)
                && self.toks[at - 1].end == self.toks[at].start
            {
                self.erase(at, at + 1);
            }
            match self.text(at) {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => { depth -= 1; if var_depth.is_some_and(|d| depth < d) { var_depth = None; } }
                _ => {}
            }
            at += 1;
        }
        Ok(())
    }
}

/// `source` with its types blanked, or why it cannot be.
pub fn strip(source: &str) -> Result<String, String> {
    let toks = Lexer::new(source).all()?;
    let mut strip = Strip {
        src: source,
        toks,
        blank: Vec::new(),
    };
    strip.run()?;
    let mut out = source.as_bytes().to_vec();
    for (start, end) in strip.blank {
        for byte in &mut out[start..end] {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| "a type held a character that is not ASCII, which this cannot blank".to_string())
}

#[cfg(test)]
mod tests {
    use super::strip;

    #[test]
    fn types_become_spaces_of_the_same_length() {
        let ts = "import type { A } from \"./a\";\nexport const n: number = 1;\nfunction f(a: string, b?: A): boolean { return (a as unknown) !== b!; }\n";
        let js = strip(ts).unwrap();
        assert_eq!(js.len(), ts.len());
        assert_eq!(js.lines().count(), ts.lines().count());
        assert_eq!(
            js,
            "                             \nexport const n         = 1;\nfunction f(a        , b    )          { return (a           ) !== b ; }\n"
        );
    }

    #[test]
    fn what_is_not_erasable_is_refused() {
        for ts in [
            "enum E { A }",
            "namespace N { }",
            "declare const x: number;",
            "class C { constructor(public x: number) {} }",
        ] {
            assert!(strip(ts).is_err(), "{ts} was stripped");
        }
    }

    #[test]
    fn deeply_nested_template_returns_error_instead_of_stack_overflow() {
        let deep = format!("const s = {}x{};", "`${".repeat(128), "}`".repeat(128));
        assert!(strip(&deep).is_err(), "deep template nesting must be refused");
        assert!(strip("const s: string = `a${`b${`c`}`}`;").is_ok());
    }
}
