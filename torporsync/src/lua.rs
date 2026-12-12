//! Minimal reader for WoW SavedVariables files: `Name = <value>` assignments of tables, strings, numbers, booleans, nil.
//! Only what the game writes; no code is ever executed.
use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub enum Lv {
    Nil,
    Bool(bool),
    Num(f64),
    Str(String),
    Table(Vec<(Lv, Lv)>),
}

impl Lv {
    pub fn get(&self, key: &str) -> Option<&Lv> {
        match self {
            Lv::Table(t) => t.iter().find(|(k, _)| matches!(k, Lv::Str(s) if s == key)).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn str(&self) -> Option<&str> {
        if let Lv::Str(s) = self { Some(s) } else { None }
    }
    pub fn num(&self) -> Option<f64> {
        if let Lv::Num(n) = self { Some(*n) } else { None }
    }
    /// Every string stored under `key`, at any depth.
    pub fn find_all<'a>(&'a self, key: &str, out: &mut Vec<&'a str>) {
        if let Lv::Table(t) = self {
            for (k, v) in t {
                match (k, v) {
                    (Lv::Str(s), Lv::Str(x)) if s == key => out.push(x),
                    _ => v.find_all(key, out),
                }
            }
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

/// -> (global name, value) pairs in file order
pub fn parse_file(text: &str) -> Result<Vec<(String, Lv)>> {
    let mut p = P { s: text.as_bytes(), i: 0 };
    let mut out = vec![];
    loop {
        p.ws();
        if p.i >= p.s.len() {
            return Ok(out);
        }
        let name = p.ident()?;
        p.ws();
        p.expect(b'=')?;
        let v = p.value(0)?;
        out.push((name, v));
    }
}

impl P<'_> {
    fn ws(&mut self) {
        loop {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.s[self.i..].starts_with(b"--") {
                while self.i < self.s.len() && self.s[self.i] != b'\n' {
                    self.i += 1;
                }
            } else {
                return;
            }
        }
    }
    fn expect(&mut self, c: u8) -> Result<()> {
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            bail!("lua: expected '{}' at byte {}", c as char, self.i)
        }
    }
    fn ident(&mut self) -> Result<String> {
        let st = self.i;
        while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_') {
            self.i += 1;
        }
        if st == self.i {
            bail!("lua: name expected at byte {}", st);
        }
        Ok(String::from_utf8_lossy(&self.s[st..self.i]).into())
    }
    fn value(&mut self, depth: u32) -> Result<Lv> {
        if depth > 64 {
            bail!("lua: nested too deep");
        }
        self.ws();
        match self.s.get(self.i).copied() {
            Some(b'{') => self.table(depth),
            Some(b'"') | Some(b'\'') => Ok(Lv::Str(self.string()?)),
            Some(c) if c == b'-' || c == b'.' || c.is_ascii_digit() => {
                let st = self.i;
                self.i += 1;
                while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || b".+-".contains(&self.s[self.i])) {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.s[st..self.i])?;
                let n = if let Some(h) = t.strip_prefix("0x") { i64::from_str_radix(h, 16)? as f64 } else { t.parse::<f64>()? };
                Ok(Lv::Num(n))
            }
            _ => match self.ident()?.as_str() {
                "nil" => Ok(Lv::Nil),
                "true" => Ok(Lv::Bool(true)),
                "false" => Ok(Lv::Bool(false)),
                w => bail!("lua: unexpected '{}'", w),
            },
        }
    }
    fn table(&mut self, depth: u32) -> Result<Lv> {
        self.expect(b'{')?;
        let (mut items, mut n) = (vec![], 0.0);
        loop {
            self.ws();
            match self.s.get(self.i) {
                None => bail!("lua: unterminated table"),
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Lv::Table(items));
                }
                Some(b',') | Some(b';') => self.i += 1,
                Some(b'[') => {
                    self.i += 1;
                    let k = self.value(depth + 1)?;
                    self.ws();
                    self.expect(b']')?;
                    self.ws();
                    self.expect(b'=')?;
                    items.push((k, self.value(depth + 1)?));
                }
                Some(c) if c.is_ascii_alphabetic() || *c == b'_' => {
                    let save = self.i;
                    let id = self.ident()?;
                    self.ws();
                    if self.s.get(self.i) == Some(&b'=') {
                        self.i += 1;
                        items.push((Lv::Str(id), self.value(depth + 1)?));
                    } else {
                        self.i = save;
                        n += 1.0;
                        items.push((Lv::Num(n), self.value(depth + 1)?));
                    }
                }
                _ => {
                    n += 1.0;
                    items.push((Lv::Num(n), self.value(depth + 1)?));
                }
            }
        }
    }
    fn string(&mut self) -> Result<String> {
        let q = self.s[self.i];
        self.i += 1;
        let mut out: Vec<u8> = vec![];
        while let Some(&c) = self.s.get(self.i) {
            self.i += 1;
            if c == q {
                return Ok(String::from_utf8_lossy(&out).into());
            }
            if c != b'\\' {
                out.push(c);
                continue;
            }
            let e = *self.s.get(self.i).ok_or_else(|| anyhow::anyhow!("lua: bad escape"))?;
            self.i += 1;
            match e {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'a' | b'b' | b'f' | b'v' => out.push(0),
                b'0'..=b'9' => {
                    let mut v = (e - b'0') as u32;
                    for _ in 0..2 {
                        match self.s.get(self.i) {
                            Some(d) if d.is_ascii_digit() => {
                                v = v * 10 + (d - b'0') as u32;
                                self.i += 1;
                            }
                            _ => break,
                        }
                    }
                    out.push(v as u8);
                }
                o => out.push(o), // \\ \" \' and a backslash-newline
            }
        }
        bail!("lua: unterminated string")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_savedvariables() {
        let t = "TorporSimDB = {\n\t[\"chars\"] = {\n\t\t[\"A-B\"] = {\n\t\t\t[\"charJson\"] = \"{\\\"n\\\":1}\\\\x\\195\\169\",\n\t\t\t[\"lvl\"] = -5.5e1,\n\t\t},\n\t}, -- [1]\n\t[\"relay\"] = { inbox = { x = { b = 'q' } }, 7, true },\n}\nOther = nil\n";
        let v = parse_file(t).unwrap();
        assert_eq!(v.len(), 2);
        let mut out = vec![];
        v[0].1.find_all("charJson", &mut out);
        assert_eq!(out, vec!["{\"n\":1}\\x\u{e9}"]);
        assert_eq!(v[0].1.get("chars").unwrap().get("A-B").unwrap().get("lvl").unwrap().num(), Some(-55.0));
        assert_eq!(v[0].1.get("relay").unwrap().get("inbox").unwrap().get("x").unwrap().get("b").unwrap().str(), Some("q"));
        assert!(parse_file("X = {").is_err());
    }
}
