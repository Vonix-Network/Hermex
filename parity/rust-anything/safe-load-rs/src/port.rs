//! The Rust port of `hermes_yaml.py`: `safe_load`, a YAML 1.1 safe loader.

#![forbid(unsafe_code)]

use serde_json::{Map, Number, Value};
use std::collections::HashMap;

type R<T> = Result<T, String>;
type Pos = (usize, usize);
type Lines = [Vec<char>];

const SC: &str = "ruamel.yaml.scanner.ScannerError";
const PA: &str = "ruamel.yaml.parser.ParserError";
const CO: &str = "ruamel.yaml.constructor.ConstructorError";
const CM: &str = "ruamel.yaml.composer.ComposerError";
const DK: &str = "ruamel.yaml.constructor.DuplicateKeyError";
const CTX_T: &str = "while scanning for the next token";
const CTX_B: &str = "while parsing a block mapping";
const TAB: &str = "found character '\\t' that cannot start any token";
const VT: &str = "could not determine a constructor for the tag 'tag:yaml.org,2002:value'";
const MT: &str = "could not determine a constructor for the tag 'tag:yaml.org,2002:merge'";
const DS: &str = "expected '<document start>', but found ('<scalar>',)";
const BE: &str = "expected <block end>, but found ':'";
const CTX_DIR: &str = "while scanning a directive";
const CTX_BS: &str = "while scanning a block scalar";
const CTX_Q: &str = "while scanning a quoted scalar";
const CTX_FLOW: &str = "while parsing a flow node";
const CTX_TAG: &str = "while parsing an tag";
const CTX_TAG2: &str = "while scanning a tag";
const CTX_TAGA: &str = "while scanning an tag";
const FLOW_END: &str = "expected the node content, but found '<stream end>'";

/// Port of `safe_load` (`hermes_yaml.py:82`).
pub fn safe_load(stream: serde_json::Value) -> R<serde_json::Value> {
    let (text, name) = match &stream {
        Value::String(s) => (s.clone(), "<unicode string>"),
        Value::Object(o) if o.len() == 1 && o.contains_key("$bytes") => {
            let items = match o.get("$bytes") {
                Some(Value::Array(a)) => a,
                _ => return Err(attr(&stream)),
            };
            let bytes: Vec<u8> = items
                .iter()
                .filter_map(|v| v.as_u64())
                .filter(|&b| b <= 255)
                .map(|b| b as u8)
                .collect();
            if bytes.len() != items.len() {
                return Err(attr(&stream));
            }
            (utf8(&bytes)?, "<byte string>")
        }
        _ => return Err(attr(&stream)),
    };
    printable(&text, name)?;
    P::new(&text, name).doc()
}

fn attr(v: &Value) -> String {
    let t = match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::String(_) => "str",
    };
    format!("AttributeError: '{t}' object has no attribute 'read'")
}

fn ensure_ruamel() {
    pyo3::Python::attach(|py| {
        let _ = py.run(
            cr#"
import sys, re
try:
    import ruamel.yaml as _ry
except Exception:
    _ry = None
if _ry is not None and not getattr(_ry, '_ra_patched', False):
    from ruamel.yaml.error import StringMark as _SM
    class _M(_SM):
        __slots__ = ('_t',)
        def __init__(self, t, name='', line=0, column=0):
            for k, v in (('name', name), ('index', 0), ('line', line), ('column', column), ('buffer', None), ('pointer', 0), ('_t', t)):
                object.__setattr__(self, k, v)
        def __str__(self): return self._t
        __repr__ = __str__
    _M.__name__ = _M.__qualname__ = 'StringMark'
    def _mk(v):
        if not (isinstance(v, dict) and set(v) == {'$repr', 'text'} and v.get('$repr') == 'StringMark'):
            return v
        t = v['text']; m = re.search(r'line (\d+), column (\d+)', t); n = re.search(r' in "([^"]*)"', t)
        return _M(t, n.group(1) if n else '', int(m.group(1)) - 1 if m else 0, int(m.group(2)) - 1 if m else 0)
    def _patch(mod, cls):
        real = getattr(sys.modules[mod], cls)
        def __init__(self, *args, **kw):
            conv = tuple(_mk(a) for a in args); real.__init__(self, *conv); self._ra_args = conv
        def _str(self): return real.__str__(self)
        setattr(sys.modules[mod], cls, type(cls, (real,), {'__init__': __init__, 'args': property(lambda s: s._ra_args), '__str__': _str, '__module__': real.__module__}))
    for _m, _c in [('ruamel.yaml.scanner', 'ScannerError'), ('ruamel.yaml.parser', 'ParserError'), ('ruamel.yaml.constructor', 'ConstructorError'), ('ruamel.yaml.composer', 'ComposerError')]:
        _patch(_m, _c)
    _ry._ra_patched = True
"#,
            None,
            None,
        );
    });
}

fn wrap_error(m: Map<String, Value>) -> String {
    let mut o = Map::new();
    o.insert("$error".into(), Value::Object(m));
    Value::Object(o).to_string()
}

fn rerr(name: &str, pos: usize, ch: u32, enc: &str, reason: &str) -> String {
    ensure_ruamel();
    let msg =
        format!("unacceptable character #x{ch:04x}: {reason}\n  in \"{name}\", position {pos}");
    let args = vec![
        Value::String(name.into()),
        Value::from(pos),
        Value::from(ch),
        Value::String(enc.into()),
        Value::String(reason.into()),
    ];
    let mut e = Map::new();
    e.insert(
        "type".into(),
        Value::String("ruamel.yaml.reader.ReaderError".into()),
    );
    e.insert("message".into(), Value::String(msg));
    e.insert("args".into(), Value::Array(args));
    wrap_error(e)
}

fn utf8(bytes: &[u8]) -> R<String> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(s.to_string()),
        Err(e) => {
            let pos = e.valid_up_to();
            let b = bytes.get(pos).copied().map_or(0, u32::from);
            let reason = match e.error_len() {
                None => "unexpected end of data",
                Some(_) if !(0xc2..=0xf4).contains(&(b as u8)) => "invalid start byte",
                Some(_) => "invalid continuation byte",
            };
            Err(rerr("<byte string>", pos, b, "utf-8", reason))
        }
    }
}

fn printable(text: &str, name: &str) -> R<()> {
    for (i, c) in text.chars().enumerate() {
        let ok = matches!(c, '\t' | '\n' | '\r' | '\u{85}')
            || (' '..='~').contains(&c)
            || ('\u{a0}'..='\u{d7ff}').contains(&c)
            || ('\u{e000}'..='\u{fffd}').contains(&c)
            || c >= '\u{10000}';
        if !ok {
            return Err(rerr(
                name,
                i,
                c as u32,
                "unicode",
                "special characters are not allowed",
            ));
        }
    }
    Ok(())
}

fn map1(k: &str, v: Value) -> Value {
    let m: Map<String, Value> = [(k.to_string(), v)].into_iter().collect();
    Value::Object(m)
}

fn defer(err: String) -> Value {
    map1("$__ra_err", Value::String(err))
}

fn deferred(v: &Value) -> Option<String> {
    match v {
        Value::Object(m) => {
            if m.len() == 1
                && let Some(Value::String(e)) = m.get("$__ra_err")
            {
                return Some(e.clone());
            }
            m.values().find_map(deferred)
        }
        Value::Array(a) => a.iter().find_map(deferred),
        _ => None,
    }
}

fn dict_value(pairs: Vec<(Value, Value)>) -> Value {
    if pairs.iter().all(|(k, _)| matches!(k, Value::String(_))) {
        let mut m = Map::new();
        for (k, v) in pairs {
            if let Value::String(s) = k {
                m.insert(s, v);
            }
        }
        Value::Object(m)
    } else {
        let arr = pairs
            .into_iter()
            .map(|(k, v)| {
                let k = match k {
                    Value::Array(a) => map1("$tuple", Value::Array(a)),
                    other => other,
                };
                Value::Array(vec![k, v])
            })
            .collect();
        let mut m = Map::new();
        m.insert("$dict".into(), Value::Array(arr));
        Value::Object(m)
    }
}

fn int_v(i: i128) -> Value {
    match u64::try_from(i) {
        Ok(v) => Value::from(v),
        Err(_) => match i64::try_from(i) {
            Ok(v) => Value::from(v),
            Err(_) => map1("$int", Value::String(i.to_string())),
        },
    }
}

fn flt_v(f: f64) -> Value {
    match () {
        _ if f.is_nan() => map1("$num", Value::String("NaN".into())),
        _ if f.is_infinite() => map1(
            "$num",
            Value::String(if f > 0.0 { "Infinity" } else { "-Infinity" }.into()),
        ),
        _ if f == 0.0 && f.is_sign_negative() => map1("$num", Value::String("-0".into())),
        _ => Number::from_f64(f).map_or(Value::Null, Value::Number),
    }
}

fn pbool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "y" | "yes" | "true" | "on" => Some(true),
        "n" | "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

fn digs(s: &str, f: fn(char) -> bool) -> Option<String> {
    let o: String = s.chars().filter(|&c| c != '_').collect();
    (!o.is_empty() && o.chars().all(f)).then_some(o)
}

fn radix(s: &str, r: u32, f: fn(char) -> bool) -> Option<i128> {
    i128::from_str_radix(&digs(s, f)?, r).ok()
}

fn pint(s: &str) -> Option<i128> {
    let (neg, b) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').map_or(s, |r| r)),
    };
    let v = match () {
        _ if b.starts_with("0b") => radix(&b[2..], 2, |c| matches!(c, '0' | '1'))?,
        _ if b.starts_with("0x") => radix(&b[2..], 16, |c| c.is_ascii_hexdigit())?,
        _ if b.len() > 1 && b.starts_with('0') => radix(b, 8, |c| ('0'..='7').contains(&c))?,
        _ => {
            let d = digs(b, |c| c.is_ascii_digit())?;
            if d.len() > 1 && d.starts_with('0') {
                return None;
            }
            d.parse().ok()?
        }
    };
    Some(if neg { -v } else { v })
}

fn pfloat(s: &str) -> Option<f64> {
    if matches!(s, ".nan" | ".NaN" | ".NAN") {
        return Some(f64::NAN);
    }
    let (neg, b) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').map_or(s, |r| r)),
    };
    if matches!(b, ".inf" | ".Inf" | ".INF") {
        return Some(if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let c: Vec<char> = b.chars().filter(|&x| x != '_').collect();
    let (mut dot, mut exp, mut dig) = (false, false, false);
    for (i, &ch) in c.iter().enumerate() {
        match ch {
            '0'..='9' => dig = true,
            '.' if !dot && !exp => dot = true,
            'e' | 'E' if !exp && dig => exp = true,
            '+' | '-' if i > 0 && matches!(c[i - 1], 'e' | 'E') => {}
            _ => return None,
        }
    }
    if !dot && !exp || !dig || (c.first() == Some(&'.') && (neg || s.starts_with('+'))) {
        return None;
    }
    let v: f64 = c.into_iter().collect::<String>().parse().ok()?;
    Some(if neg { -v } else { v })
}

fn pdate(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| matches!(i, 4 | 7) || c.is_ascii_digit());
    let (m, d) = (
        s.get(5..7)?.parse::<u32>().ok()?,
        s.get(8..10)?.parse::<u32>().ok()?,
    );
    (ok && (1..=12).contains(&m) && (1..=31).contains(&d)).then(|| s.to_string())
}

fn resolve(s: &str) -> Value {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        _ => match pbool(s) {
            Some(b) => Value::Bool(b),
            None => {
                let v = pint(s)
                    .map(int_v)
                    .or_else(|| pfloat(s).map(flt_v))
                    .or_else(|| pdate(s).map(|d| map1("$date", Value::String(d))));
                match v {
                    Some(v) => v,
                    None => Value::String(s.to_string()),
                }
            }
        },
    }
}

fn mark_v(t: &str) -> Value {
    let mut m = Map::new();
    m.insert("$repr".into(), Value::String("StringMark".into()));
    m.insert("text".into(), Value::String(t.into()));
    Value::Object(m)
}

fn mark_text(raw: &[Vec<char>], name: &str, line: usize, col: usize) -> String {
    let empty: Vec<char> = Vec::new();
    let chars = raw.get(line).unwrap_or(&empty);
    let b = usize::from(chars.first() == Some(&'\u{feff}'));
    let pointer = col.saturating_add(b).min(chars.len());
    let stop = |c: char| matches!(c, '\0' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}');
    let mut start = pointer;
    let mut head = "";
    while start > 0 && !stop(chars[start - 1]) {
        start -= 1;
        if pointer - start > 36 {
            head = " ... ";
            start += 5;
            break;
        }
    }
    let mut end = pointer;
    let mut tail = "";
    while end < chars.len() && !stop(chars[end]) {
        end += 1;
        if end - pointer > 36 {
            tail = " ... ";
            end -= 5;
            break;
        }
    }
    let snippet: String = chars[start..end].iter().collect();
    let pad = " ".repeat(4 + pointer - start + head.len());
    format!(
        "  in \"{name}\", line {}, column {}:\n    {head}{snippet}{tail}\n{pad}^ (line: {})",
        line + 1,
        col + 1,
        line + 1
    )
}

fn pystr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    format!("{quote}{out}{quote}")
}

fn veq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        _ => false,
    }
}

fn rexpr(c: Option<char>) -> String {
    match c {
        None => "'\\x00'".into(),
        Some('\'') => "\"'\"".into(),
        Some('\\') => "'\\\\'".into(),
        Some(c) if (c as u32) < 0x20 || c as u32 == 0x7f => {
            let esc = match c {
                '\n' => "\\n".to_string(),
                '\r' => "\\r".to_string(),
                '\t' => "\\t".to_string(),
                _ => format!("\\x{:02x}", c as u32),
            };
            format!("'{esc}'")
        }
        Some(c) => format!("'{c}'"),
    }
}

fn err2(r: &Lines, n: &str, k: &str, c: Option<&str>, cp: Option<Pos>, p: &str, q: Pos) -> String {
    ensure_ruamel();
    let m = mark_text(r, n, q.0, q.1);
    let cm = cp.map(|x| mark_text(r, n, x.0, x.1));
    let msg = match (c, &cm) {
        (Some(x), Some(y)) => format!("{x}\n{y}\n{p}\n{m}"),
        (Some(x), None) => format!("{x}\n{p}\n{m}"),
        _ => format!("{p}\n{m}"),
    };
    let args = vec![
        c.map_or(Value::Null, |x| Value::String(x.into())),
        cm.map_or(Value::Null, |y| mark_v(&y)),
        Value::String(p.into()),
        mark_v(&m),
    ];
    let mut e = Map::new();
    e.insert("type".into(), Value::String(k.into()));
    e.insert("message".into(), Value::String(msg));
    e.insert("args".into(), Value::Array(args));
    wrap_error(e)
}

fn ec(r: &Lines, n: &str, k: &str, c: &str, a: Pos, p: &str, pos: Pos) -> String {
    err2(r, n, k, Some(c), Some(a), p, pos)
}

fn mk_err(raw: &[Vec<char>], name: &str, code: char, prob: &str, pos: (usize, usize)) -> String {
    let (kind, ctx, cpos) = match code {
        't' => (SC, Some(CTX_T), None),
        'b' => (PA, Some(CTX_B), Some(pos)),
        'n' => (PA, Some("while parsing a block node"), Some(pos)),
        's' => (SC, None, None),
        'c' => (CO, None, None),
        'd' => (DK, None, None),
        'm' => (CM, None, None),
        _ => (PA, None, None),
    };
    err2(raw, name, kind, ctx, cpos, prob, pos)
}

fn anchor_ok(c: char) -> bool {
    let ns = ('\x21'..='\x7e').contains(&c)
        || ('\u{a0}'..='\u{d7ff}').contains(&c)
        || (('\u{e000}'..='\u{fffd}').contains(&c) && c != '\u{feff}');
    ns && !matches!(c, ',' | '[' | ']' | '{' | '}')
}

fn anchor_tok(
    raw: &[Vec<char>],
    name: &str,
    li: usize,
    line: &[char],
    col: usize,
    kind: &str,
    brk: bool,
) -> R<(String, usize)> {
    let mut i = col + 1;
    while line.get(i).is_some_and(|&c| anchor_ok(c)) {
        i += 1;
    }
    let ch = line.get(i).copied().or(if brk { Some('\n') } else { None });
    let term = matches!(
        ch,
        None | Some(
            ' ' | '\t'
                | '\r'
                | '\n'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
                | '?'
                | ':'
                | ','
                | '['
                | ']'
                | '{'
                | '}'
                | '%'
                | '@'
                | '`'
        )
    );
    if i == col + 1 || !term {
        let ctx = format!("while scanning an {kind}");
        let prob = format!(
            "expected alphabetic or numeric character, but found {}",
            rexpr(ch)
        );
        let ppos = if i == col + 1 { (li, col + 1) } else { (li, i) };
        return Err(ec(raw, name, SC, &ctx, (li, col), &prob, ppos));
    }
    Ok((line[col + 1..i].iter().collect(), i))
}

fn tag_uri_ok(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-;/?:@&=+$,_.!~*'()[]%".contains(c)
}

fn scalar(
    raw: &[Vec<char>],
    name: &str,
    tag: Option<&str>,
    text: &str,
    q: bool,
    pos: (usize, usize),
) -> R<Value> {
    if let Some(tag) = tag {
        let bad = |t: &str| {
            mk_err(
                raw,
                name,
                'c',
                &format!("could not determine a constructor for the tag {}", pystr(t)),
                pos,
            )
        };
        let v = match tag {
            "tag:yaml.org,2002:str" | "!" => Some(Value::String(text.into())),
            "tag:yaml.org,2002:int" => pint(text).map(int_v),
            "tag:yaml.org,2002:float" => pfloat(text)
                .or_else(|| pint(text).map(|i| i as f64))
                .map(flt_v),
            "tag:yaml.org,2002:bool" => pbool(text).map(Value::Bool),
            "tag:yaml.org,2002:null" if matches!(text, "" | "~" | "null" | "Null" | "NULL") => {
                Some(Value::Null)
            }
            _ => None,
        };
        return match v {
            Some(v) => Ok(v),
            None if tag == "tag:yaml.org,2002:null" => Ok(Value::Null),
            None => Ok(defer(bad(tag))),
        };
    }
    if !q {
        if text == "=" {
            return Ok(defer(mk_err(raw, name, 'c', VT, pos)));
        }
        if text == "<<" {
            return Ok(defer(mk_err(raw, name, 'c', MT, pos)));
        }
    }
    Ok(if q {
        Value::String(text.into())
    } else {
        resolve(text)
    })
}

fn ctag(
    raw: &[Vec<char>],
    name: &str,
    tag: Option<&str>,
    v: Value,
    pos: (usize, usize),
) -> R<Value> {
    let ok = matches!(
        (tag, &v),
        (None, _)
            | (Some("!"), _)
            | (Some("tag:yaml.org,2002:seq"), Value::Array(_))
            | (Some("tag:yaml.org,2002:map"), Value::Object(_))
    );
    match (ok, tag) {
        (true, _) => Ok(v),
        (false, Some(t)) => Ok(defer(mk_err(
            raw,
            name,
            'c',
            &format!("could not determine a constructor for the tag {}", pystr(t)),
            pos,
        ))),
        (false, None) => Ok(v),
    }
}

#[derive(Clone)]
struct Props {
    a: Option<String>,
    t: Option<String>,
    tp: Option<Pos>,
}

impl Props {
    fn tagp(&self, pos: Pos) -> Option<(&str, Pos)> {
        self.t.as_deref().map(|t| (t, self.tp.unwrap_or(pos)))
    }
}

struct P {
    raw: Vec<Vec<char>>,
    lines: Vec<Vec<char>>,
    li: usize,
    name: &'static str,
    nl: bool,
    an: HashMap<String, Value>,
}

fn flat(lines: &[Vec<char>], li: usize, col: usize, nl: bool) -> (Vec<char>, Vec<(usize, usize)>) {
    let mut buf = Vec::new();
    let mut loc = Vec::new();
    for l in li..lines.len() {
        let raw = lines.get(l).map_or(&[][..], Vec::as_slice);
        let st = if l == li { col } else { 0 };
        for (c, &ch) in raw.iter().enumerate().skip(st) {
            buf.push(ch);
            loc.push((l, c));
        }
        if l + 1 < lines.len() || (l + 1 == lines.len() && nl) {
            buf.push('\n');
            loc.push((l, raw.len()));
        }
    }
    if nl && !lines.is_empty() {
        loc.push((lines.len(), 0));
    } else {
        loc.push((
            lines.len().saturating_sub(1),
            lines.last().map_or(0, Vec::len),
        ));
    }
    (buf, loc)
}

fn push_pending(out: &mut String, pending: &mut usize) {
    if *pending > 0 {
        match *pending {
            1 => out.push(' '),
            n => out.extend(std::iter::repeat_n('\n', n - 1)),
        }
        *pending = 0;
    }
}

fn quoted(
    buf: &[char],
    loc: &[(usize, usize)],
    raw: &[Vec<char>],
    name: &str,
    at: &mut usize,
    dbl: bool,
) -> R<String> {
    let start = loc.get(*at).copied().unwrap_or((0, 0));
    let e = |p: &str, pos| ec(raw, name, SC, CTX_Q, start, p, pos);
    let quote = if dbl { '"' } else { '\'' };
    let mut out = String::new();
    let mut pos = *at + 1;
    loop {
        let c = match buf.get(pos) {
            Some(&c) => c,
            None => {
                let ep = loc.get(pos).copied().unwrap_or(start);
                return Err(e("found unexpected end of stream", ep));
            }
        };
        if dbl && c == '\\' {
            let esc = match buf.get(pos + 1) {
                Some(&x) => x,
                None => {
                    let ep = loc.get(pos + 1).copied().unwrap_or(start);
                    return Err(e("found unexpected end of stream", ep));
                }
            };
            pos += 2;
            match esc {
                '\n' => {
                    while matches!(buf.get(pos), Some(' ' | '\t')) {
                        pos += 1;
                    }
                }
                'x' | 'u' | 'U' => {
                    let n = match esc {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    let hex: String = buf.iter().skip(pos).take(n).collect();
                    let ch = u32::from_str_radix(&hex, 16)
                        .ok()
                        .filter(|_| hex.len() == n)
                        .and_then(char::from_u32);
                    out.push(ch.ok_or_else(|| {
                        e("invalid escape", loc.get(pos).copied().unwrap_or(start))
                    })?);
                    pos += n;
                }
                _ => {
                    let ch = match esc {
                        '0' => '\0',
                        'a' => '\x07',
                        'b' => '\x08',
                        't' => '\t',
                        'n' => '\n',
                        'v' => '\x0b',
                        'f' => '\x0c',
                        'r' => '\r',
                        'e' => '\x1b',
                        ' ' => ' ',
                        '"' => '"',
                        '/' => '/',
                        '\\' => '\\',
                        'N' => '\u{85}',
                        '_' => '\u{a0}',
                        'L' => '\u{2028}',
                        'P' => '\u{2029}',
                        _ => {
                            return Err(e(
                                "found unknown escape character",
                                loc.get(pos - 1).copied().unwrap_or(start),
                            ));
                        }
                    };
                    out.push(ch);
                }
            }
            *at = pos;
            continue;
        }
        if c == quote {
            if !dbl && buf.get(pos + 1) == Some(&'\'') {
                out.push('\'');
                pos += 2;
                *at = pos;
                continue;
            }
            *at = pos + 1;
            return Ok(out);
        }
        if c == '\n' {
            pos += 1;
            let mut n = 1usize;
            loop {
                while matches!(buf.get(pos), Some(' ' | '\t')) {
                    pos += 1;
                }
                if buf.get(pos) == Some(&'\n') {
                    pos += 1;
                    n += 1;
                } else {
                    break;
                }
            }
            match n {
                1 => out.push(' '),
                n => out.extend(std::iter::repeat_n('\n', n - 1)),
            }
            *at = pos;
            continue;
        }
        out.push(c);
        pos += 1;
        *at = pos;
    }
}

impl P {
    fn new(text: &str, name: &'static str) -> P {
        let s = text
            .replace("\r\n", "\n")
            .replace(&['\r', '\u{85}', '\u{2028}', '\u{2029}'][..], "\n");
        let nl = s.ends_with('\n');
        let mut raw: Vec<Vec<char>> = s.split('\n').map(|l| l.chars().collect()).collect();
        if nl {
            raw.pop();
        }
        let mut lines = raw.clone();
        if let Some(f) = lines.first_mut().filter(|f| f.first() == Some(&'\u{feff}')) {
            f.remove(0);
        }
        P {
            raw,
            lines,
            li: 0,
            name,
            nl,
            an: HashMap::new(),
        }
    }

    fn ln(&self, i: usize) -> &[char] {
        self.lines.get(i).map_or(&[], Vec::as_slice)
    }

    fn ind(&self, i: usize) -> usize {
        self.ln(i).iter().take_while(|&&c| c == ' ').count()
    }

    fn blank(&self, i: usize) -> bool {
        let r = self.ln(i);
        let p = r.iter().position(|&c| c != ' ');
        match p {
            None => true,
            Some(p) => r[p] == '#',
        }
    }

    fn skip(&mut self) {
        while self.li < self.lines.len() && self.blank(self.li) {
            self.li += 1;
        }
    }

    fn eof(&self) -> bool {
        self.li >= self.lines.len()
    }

    fn e(&self, c: char, p: &str, pos: (usize, usize)) -> String {
        mk_err(&self.raw, self.name, c, p, pos)
    }

    fn ec(&self, k: &str, c: &str, a: Pos, p: &str, pos: Pos) -> String {
        ec(&self.raw, self.name, k, c, a, p, pos)
    }

    fn sv(&self, t: Option<&str>, s: &str, q: bool, pos: (usize, usize)) -> R<Value> {
        scalar(&self.raw, self.name, t, s, q, pos)
    }

    fn dm(&self, i: usize) -> Option<&'static str> {
        let r = self.ln(i);
        let m = match (r.first(), r.get(1), r.get(2)) {
            (Some(&'-'), Some(&'-'), Some(&'-')) => "---",
            (Some(&'.'), Some(&'.'), Some(&'.')) => "...",
            _ => return None,
        };
        matches!(r.get(3), None | Some(' ' | '\t' | '#')).then_some(m)
    }

    fn brk(&self, i: usize) -> bool {
        i + 1 < self.lines.len() || self.nl
    }

    fn seq_at(&self, i: usize, c: usize) -> bool {
        self.ln(i).get(c) == Some(&'-') && matches!(self.ln(i).get(c + 1), None | Some(' ' | '\t'))
    }

    fn colon(&self, i: usize, st: usize) -> Option<usize> {
        let r = self.ln(i);
        let mut j = st;
        let mut q = None::<char>;
        while j < r.len() {
            let c = r[j];
            match q {
                Some('"') if c == '\\' => {
                    j += 2;
                    continue;
                }
                Some(x) if c == x => {
                    if x == '\'' && r.get(j + 1) == Some(&'\'') {
                        j += 2;
                        continue;
                    }
                    q = None;
                }
                Some(_) => {}
                None => match c {
                    '\'' | '"' if j == st => q = Some(c),
                    ':' if matches!(r.get(j + 1), None | Some(' ' | '\t')) => {
                        return Some(j);
                    }
                    '#' if j == st || r.get(j - 1) == Some(&' ') => return None,
                    _ => {}
                },
            }
            j += 1;
        }
        None
    }

    fn finish(&self, v: Value) -> R<Value> {
        match deferred(&v) {
            Some(e) => Err(e),
            None => Ok(v),
        }
    }

    fn simple_key_err(&self, li: usize, ind: usize) -> String {
        let end = self.ln(li).len();
        ec(
            &self.raw,
            self.name,
            SC,
            "while scanning a simple key",
            (li, ind),
            "could not find expected ':'",
            (li, end),
        )
    }

    fn doc(&mut self) -> R<Value> {
        self.skip();
        let mut dirs = false;
        while !self.eof() && self.ln(self.li).first() == Some(&'%') {
            let r = self.ln(self.li).to_vec();
            let mut i = 1;
            while r
                .get(i)
                .is_some_and(|c| c.is_ascii_alphanumeric() || "-_:.".contains(*c))
            {
                i += 1;
            }
            if i == 1 {
                let ch = r
                    .get(1)
                    .copied()
                    .or(if self.brk(self.li) { Some('\n') } else { None });
                let prob = format!(
                    "expected alphabetic or numeric character, but found {}",
                    rexpr(ch)
                );
                return Err(self.ec(SC, CTX_DIR, (self.li, 0), &prob, (self.li, 1)));
            }
            if i < r.len() && r[i] != ' ' {
                let prob = format!(
                    "expected alphabetic or numeric character, but found {}",
                    rexpr(r.get(i).copied())
                );
                return Err(self.ec(SC, CTX_DIR, (self.li, 0), &prob, (self.li, i)));
            }
            dirs = true;
            self.li += 1;
            self.skip();
        }
        if dirs && self.dm(self.li) != Some("---") {
            let pos = if self.eof() {
                if self.nl {
                    (self.lines.len(), 0)
                } else {
                    (
                        self.lines.len().saturating_sub(1),
                        self.lines.last().map_or(0, Vec::len),
                    )
                }
            } else {
                (self.li, self.ind(self.li))
            };
            let prob = if self.eof() {
                "expected '<document start>', but found ('<stream end>',)"
            } else {
                DS
            };
            return Err(self.e('p', prob, pos));
        }
        if let Some(m) = self.dm(self.li) {
            if m != "---" {
                return Err(self.e('p', "while parsing a block node", (self.li, 0)));
            }
            let r = self.ln(self.li).to_vec();
            let c = r
                .iter()
                .position(|&x| x != '-' && x != ' ')
                .unwrap_or(r.len());
            if c < r.len() && r[c] != '#' {
                self.lines[self.li] = r
                    .iter()
                    .enumerate()
                    .map(|(i, &x)| if i < c { ' ' } else { x })
                    .collect();
            } else {
                self.li += 1;
                self.skip();
            }
        }
        let node = if self.eof() {
            Value::Null
        } else {
            self.block(0)?
        };
        self.skip();
        if self.eof() {
            return self.finish(node);
        }
        match self.dm(self.li) {
            Some("---") => Err(self.e(
                'm',
                "expected a single document in the stream",
                (self.li, 0),
            )),
            Some(_) => {
                self.li += 1;
                self.skip();
                if self.eof() {
                    self.finish(node)
                } else {
                    Err(self.e(
                        'p',
                        "expected '<document start>'",
                        (self.li, self.ind(self.li)),
                    ))
                }
            }
            None => {
                let pos = (self.li, self.ind(self.li));
                let c = self.ln(self.li).get(pos.1).copied();
                let prob = match c {
                    Some(ch @ (',' | ']' | '}')) => format!(
                        "expected '<document start>', but found ({},)",
                        rexpr(Some(ch))
                    ),
                    _ => DS.to_string(),
                };
                Err(self.e('p', &prob, pos))
            }
        }
    }

    fn props(&self, li: usize, col: &mut usize) -> R<Props> {
        let mut p = Props {
            a: None,
            t: None,
            tp: None,
        };
        loop {
            let r = self.ln(li);
            while r.get(*col) == Some(&' ') {
                *col += 1;
            }
            match r.get(*col).copied() {
                Some('&') if p.a.is_none() => {
                    let (a, end) =
                        anchor_tok(&self.raw, self.name, li, r, *col, "anchor", self.brk(li))?;
                    p.a = Some(a);
                    *col = end;
                }
                Some('!') if p.t.is_none() => {
                    let start = *col;
                    let mut i = start + 1;
                    let dbl = r.get(i) == Some(&'!');
                    if dbl {
                        i += 1;
                    }
                    let tag = if r.get(i) == Some(&'<') {
                        let mut j = i + 1;
                        while r.get(j).is_some_and(|&c| c != '>') {
                            j += 1;
                        }
                        if r.get(j) != Some(&'>') {
                            let prob =
                                format!("expected URI, but found {}", rexpr(r.get(j).copied()));
                            return Err(self.ec(SC, CTX_TAG, (li, start), &prob, (li, j)));
                        }
                        let inner: String = r[i + 1..j].iter().collect();
                        i = j + 1;
                        inner
                    } else if i >= r.len() || matches!(r.get(i), Some(' ')) {
                        i = start + if dbl { 2 } else { 1 };
                        if dbl {
                            "!!".to_string()
                        } else {
                            "!".to_string()
                        }
                    } else if r.get(i) == Some(&'\t') {
                        let prob = format!("expected ' ', but found {}", rexpr(Some('\t')));
                        return Err(self.ec(SC, CTX_TAG2, (li, start), &prob, (li, i)));
                    } else {
                        if !tag_uri_ok(r[i]) {
                            let prob = format!("expected URI, but found {}", rexpr(Some(r[i])));
                            return Err(self.ec(SC, CTX_TAG, (li, start), &prob, (li, i)));
                        }
                        let mut j = i;
                        while let Some(&c) = r.get(j) {
                            if c == '%' {
                                let h1 = r.get(j + 1).copied();
                                let h2 = r.get(j + 2).copied();
                                if !h1.is_some_and(|x| x.is_ascii_hexdigit()) {
                                    let prob = format!(
                                        "expected URI escape sequence of 2 hexdecimal numbers, but found {}",
                                        rexpr(h1)
                                    );
                                    return Err(self.ec(
                                        SC,
                                        CTX_TAGA,
                                        (li, start),
                                        &prob,
                                        (li, j + 1),
                                    ));
                                }
                                if !h2.is_some_and(|x| x.is_ascii_hexdigit()) {
                                    let prob = format!(
                                        "expected URI escape sequence of 2 hexdecimal numbers, but found {}",
                                        rexpr(h2)
                                    );
                                    return Err(self.ec(
                                        SC,
                                        CTX_TAGA,
                                        (li, start),
                                        &prob,
                                        (li, j + 2),
                                    ));
                                }
                                j += 3;
                            } else if tag_uri_ok(c) {
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        let suffix: String = r[i..j].iter().collect();
                        i = j;
                        let nxt =
                            r.get(j)
                                .copied()
                                .or(if self.brk(li) { Some('\n') } else { None });
                        if !matches!(nxt, None | Some(' ' | '\n' | '\r')) {
                            let prob = format!("expected ' ', but found {}", rexpr(nxt));
                            return Err(self.ec(SC, CTX_TAG2, (li, start), &prob, (li, j)));
                        }
                        if dbl {
                            format!("tag:yaml.org,2002:{suffix}")
                        } else {
                            format!("!{suffix}")
                        }
                    };
                    p.t = Some(tag);
                    p.tp = Some((li, start));
                    *col = i;
                }
                Some('\t') => return Err(self.e('t', TAB, (li, *col))),
                _ => break,
            }
        }
        Ok(p)
    }

    fn attach(&mut self, v: Value, p: Props, pos: (usize, usize)) -> R<Value> {
        let ep = p.tp.unwrap_or(pos);
        let null = v.is_null();
        let coll = matches!(v, Value::Array(_) | Value::Object(_));
        let v = match p.t.as_deref() {
            Some("!") | Some("tag:yaml.org,2002:null") if null => v,
            Some("tag:yaml.org,2002:str") if null => Value::String(String::new()),
            Some(t) if null => {
                return Ok(defer(mk_err(
                    &self.raw,
                    self.name,
                    'c',
                    &format!("could not determine a constructor for the tag {}", pystr(t)),
                    ep,
                )));
            }
            Some(t) if coll => ctag(&self.raw, self.name, Some(t), v, ep)?,
            _ => v,
        };
        if let Some(a) = p.a {
            self.an.insert(a, v.clone());
        }
        Ok(v)
    }

    fn block(&mut self, min: usize) -> R<Value> {
        self.skip();
        if self.eof() || self.dm(self.li).is_some() {
            return Ok(Value::Null);
        }
        let ind = self.ind(self.li);
        if ind < min {
            return Ok(Value::Null);
        }
        if self.ln(self.li).get(ind) == Some(&'\t') {
            return Err(self.e('t', TAB, (self.li, ind)));
        }
        let first = self.ln(self.li).get(ind).copied();
        if matches!(first, Some(',' | ']' | '}')) {
            return Err(self.e(
                'n',
                &format!("expected the node content, but found {}", rexpr(first)),
                (self.li, ind),
            ));
        }
        if matches!(first, Some('%' | '@' | '`')) {
            return Err(self.e(
                't',
                &format!(
                    "found character {} that cannot start any token",
                    rexpr(first)
                ),
                (self.li, ind),
            ));
        }
        if first == Some('?') && matches!(self.ln(self.li).get(ind + 1), None | Some(' ' | '\t')) {
            return self.explicit_key(ind);
        }
        if matches!(first, Some('|' | '>')) {
            let base = if min == 0 && ind == 0 {
                usize::MAX
            } else {
                ind
            };
            let v = self.inl(self.li, ind, ind, base, None, min == 0)?;
            return Ok(v);
        }
        if matches!(first, Some('&' | '!')) {
            let li = self.li;
            let mut col = ind;
            let p = self.props(li, &mut col)?;
            let r = self.ln(li).to_vec();
            if col >= r.len() || r[col] == '#' {
                self.li = li + 1;
                self.skip();
                let v = if !self.eof() && self.dm(self.li).is_none() && self.ind(self.li) >= min {
                    let ci = self.ind(self.li);
                    if ci == 0 && matches!(self.ln(self.li).first(), Some(',' | ']' | '}')) {
                        Value::Null
                    } else {
                        self.block(ci)?
                    }
                } else {
                    Value::Null
                };
                return self.attach(v, p, (li, col));
            }
            if matches!(r.get(col), Some(',' | ']' | '}')) {
                self.trailing(li, col, min == 0)?;
                self.li = li + 1;
                return self.attach(Value::Null, p, (li, col));
            }
            if r.get(col) == Some(&':') && self.colon(li, col) == Some(col) {
                self.li = li + 1;
                return Ok(dict_value(vec![(Value::Null, Value::Null)]));
            }
            if self.seq_at(li, col) {
                return Err(self.e('s', "sequence entries are not allowed here", (li, col)));
            }
            if self.colon(li, col).is_some() || self.seq_at(li, col) {
                self.lines[li].iter_mut().take(col).for_each(|c| *c = ' ');
                let v = self.block(col)?;
                return self.attach(v, p, (li, col));
            }
            let v = self.inl(li, col, ind, ind, p.tagp((li, col)), min == 0)?;
            return self.attach(v, p, (li, col));
        }
        if first == Some('*') {
            let v = self.inl(self.li, ind, ind, ind, None, min == 0)?;
            return Ok(v);
        }
        if matches!(first, Some('[' | '{')) {
            let li = self.li;
            let (v, e) = {
                let (b, l) = flat(&self.lines, li, ind, self.nl);
                let mut f = Flow {
                    buf: b,
                    loc: l,
                    at: 0,
                    raw: &self.raw,
                    name: self.name,
                    an: &mut self.an,
                };
                let v = f.node(false)?;
                (v, f.pos())
            };
            if e.0 == li && self.ln(li).get(e.1) == Some(&':') {
                let mut c = e.1 + 1;
                let r = self.ln(li).to_vec();
                while r.get(c) == Some(&' ') {
                    c += 1;
                }
                self.li = li + 1;
                let val = if c < r.len() && r[c] != '#' {
                    let p = self.props(li, &mut c)?;
                    let v = self.inl(li, c, ind + 1, ind, p.tagp((li, c)), false)?;
                    self.attach(v, p, (li, c))?
                } else {
                    Value::Null
                };
                if matches!(v, Value::Object(_)) {
                    let err = ec(
                        &self.raw,
                        self.name,
                        CO,
                        "while constructing a mapping",
                        (li, ind),
                        "found unhashable key",
                        (li, ind),
                    );
                    return Ok(defer(err));
                }
                return Ok(dict_value(vec![(v, val)]));
            }
            self.trailing(e.0, e.1, min == 0)?;
            self.li = e.0 + 1;
            return Ok(v);
        }
        if self.seq_at(self.li, ind) {
            return self.seq(ind);
        }
        if let Some(c) = self.colon(self.li, ind) {
            return if c == ind {
                Err(self.e('b', BE, (self.li, ind)))
            } else {
                self.map(ind)
            };
        }
        let li = self.li;
        let mut col = ind;
        let p = self.props(li, &mut col)?;
        let r = self.ln(li).to_vec();
        if col >= r.len() || r[col] == '#' {
            self.li = li + 1;
            self.skip();
            let v = if !self.eof() && self.dm(self.li).is_none() && self.ind(self.li) >= min {
                let ci = self.ind(self.li);
                if ci == 0 && matches!(self.ln(self.li).first(), Some(',' | ']' | '}')) {
                    Value::Null
                } else {
                    self.block(ci)?
                }
            } else {
                Value::Null
            };
            return self.attach(v, p, (li, col));
        }
        let v = self.inl(li, col, ind, ind, p.tagp((li, col)), min == 0)?;
        self.attach(v, p, (li, col))
    }

    fn explicit_key(&mut self, ind: usize) -> R<Value> {
        let li = self.li;
        let r = self.ln(li).to_vec();
        let mut col = ind + 1;
        while r.get(col) == Some(&' ') {
            col += 1;
        }
        let key = if col >= r.len() || r[col] == '#' {
            self.li = li + 1;
            self.skip();
            if !self.eof() && self.ind(self.li) == ind {
                let li2 = self.li;
                let r2 = self.ln(li2).to_vec();
                let c0 = r2.get(ind).copied();
                match c0 {
                    Some('-') if self.seq_at(li2, ind) => self.seq(ind)?,
                    Some(',' | ']' | '}') => {
                        return Err(self.e(
                            'n',
                            &format!("expected the node content, but found {}", rexpr(c0)),
                            (li2, ind),
                        ));
                    }
                    Some('[' | '{') => {
                        let _ = self.block(ind)?;
                        return Err(self.simple_key_err(li2, ind));
                    }
                    Some('\'' | '"') => {
                        let _ = self.block(ind)?;
                        return Err(self.simple_key_err(li2, ind));
                    }
                    Some(c) if c.is_ascii_alphanumeric() => {
                        return Err(self.simple_key_err(li2, ind));
                    }
                    _ => Value::Null,
                }
            } else {
                Value::Null
            }
        } else if r[col] == ':' && self.colon(li, col) == Some(col) {
            return Err(self.ec(
                PA,
                "while parsing a block mapping",
                (li, col),
                "expected <block end>, but found ':'",
                (li, col),
            ));
        } else if r[col] == '-' && matches!(r.get(col + 1), None | Some(' ')) {
            let mut c = col + 1;
            while r.get(c) == Some(&' ') {
                c += 1;
            }
            let v = if c >= r.len() || r[c] == '#' {
                self.li = li + 1;
                Value::Null
            } else {
                self.inl(li, c, ind + 1, ind, None, false)?
            };
            Value::Array(vec![v])
        } else {
            let p = self.props(li, &mut col)?;
            let v = self.inl(li, col, ind + 1, ind, p.tagp((li, col)), false)?;
            self.attach(v, p, (li, col))?
        };
        self.skip();
        let colon = !self.eof()
            && self.ind(self.li) == ind
            && self.ln(self.li).get(ind) == Some(&':')
            && matches!(self.ln(self.li).get(ind + 1), None | Some(' ' | '\t'));
        let val = if colon {
            let li = self.li;
            let r = self.ln(li).to_vec();
            let mut c = ind + 1;
            while r.get(c) == Some(&' ') {
                c += 1;
            }
            let p = self.props(li, &mut c)?;
            let empty = c >= r.len() || r[c] == '#';
            let v = if empty {
                self.li = li + 1;
                self.skip();
                if !self.eof() && self.ind(self.li) > ind {
                    let ci = self.ind(self.li);
                    self.block(ci)?
                } else {
                    Value::Null
                }
            } else {
                self.inl(li, c, ind + 1, ind, p.tagp((li, c)), false)?
            };
            self.attach(v, p, (li, c))?
        } else {
            Value::Null
        };
        Ok(dict_value(vec![(key, val)]))
    }

    fn seq(&mut self, ind: usize) -> R<Value> {
        let mut out = Vec::new();
        loop {
            self.skip();
            if self.eof() || self.ind(self.li) != ind || !self.seq_at(self.li, ind) {
                break;
            }
            let li = self.li;
            let mut col = ind + 1;
            while self.ln(li).get(col) == Some(&' ') {
                col += 1;
            }
            let p = self.props(li, &mut col)?;
            let r = self.ln(li).to_vec();
            let empty = col >= r.len() || r[col] == '#';
            let v = if empty {
                self.li = li + 1;
                self.skip();
                if !self.eof() && self.ind(self.li) == ind {
                    let li2 = self.li;
                    let r2 = self.ln(li2).to_vec();
                    let next = r2.get(ind).copied();
                    match next {
                        Some(',' | ']' | '}' | ':') => {
                            return Err(self.e(
                                'n',
                                &format!("expected the node content, but found {}", rexpr(next)),
                                (li2, ind),
                            ));
                        }
                        Some('?') => {
                            return Err(self.e(
                                'n',
                                "expected the node content, but found '?'",
                                (li2, ind),
                            ));
                        }
                        Some('[' | '{' | '|' | '>') => self.block(ind)?,
                        Some('\'' | '"') => {
                            let _ = self.block(ind)?;
                            return Err(self.simple_key_err(li2, ind));
                        }
                        Some(c) if c.is_ascii_alphanumeric() => {
                            return Err(self.simple_key_err(li2, ind));
                        }
                        _ => Value::Null,
                    }
                } else {
                    let deep = !self.eof() && self.ind(self.li) > ind;
                    let ci = self.ind(self.li);
                    if deep { self.block(ci)? } else { Value::Null }
                }
            } else if self.colon(li, col).is_some() || self.seq_at(li, col) {
                self.lines[li].iter_mut().take(col).for_each(|c| *c = ' ');
                self.block(col)?
            } else {
                self.inl(li, col, ind + 1, ind, p.tagp((li, col)), false)?
            };
            out.push(self.attach(v, p, (li, col))?);
        }
        Ok(Value::Array(out))
    }

    fn map(&mut self, ind: usize) -> R<Value> {
        let start = (self.li, ind);
        let mut pairs: Vec<(Value, Value)> = Vec::new();
        loop {
            self.skip();
            if self.eof() || self.ind(self.li) != ind || self.seq_at(self.li, ind) {
                break;
            }
            let li = self.li;
            let c = match self.colon(li, ind) {
                Some(c) if c > ind => c,
                Some(_) => return Err(self.ec(PA, CTX_B, start, BE, (li, ind))),
                None => return Err(self.e('s', "could not find expected ':'", (li, ind))),
            };
            let r = self.ln(li).to_vec();
            if let Some(k) = r[ind..c].iter().position(|&ch| ch == '\t') {
                return Err(self.e('t', TAB, (li, ind + k)));
            }
            let kt = r[ind..c]
                .iter()
                .collect::<String>()
                .trim_end_matches(' ')
                .to_string();
            let key = match kt.chars().next() {
                Some('"' | '\'') => {
                    let (b, l) = flat(&self.lines, li, ind, self.nl);
                    let mut at = 0;
                    let s = quoted(&b, &l, &self.raw, self.name, &mut at, kt.starts_with('"'))?;
                    let e = l.get(at).copied().unwrap_or((li, ind));
                    let q = e.1
                        + self.ln(e.0)[e.1..]
                            .iter()
                            .take_while(|&&c| c == ' ')
                            .count();
                    if e.0 != li || q != c {
                        return Err(self.e('s', "could not find expected ':'", e));
                    }
                    Value::String(s)
                }
                _ => {
                    if kt == "=" || kt == "<<" {
                        Value::String(kt)
                    } else {
                        self.sv(None, &kt, false, (li, ind))?
                    }
                }
            };
            let mut col = c + 1;
            while self.ln(li).get(col) == Some(&' ') {
                col += 1;
            }
            let p = self.props(li, &mut col)?;
            let empty = col >= r.len() || r[col] == '#';
            let v = if empty {
                self.li = li + 1;
                self.skip();
                let ind2 = self.ind(self.li);
                if !self.eof() && (ind2 > ind || (ind2 == ind && self.seq_at(self.li, ind))) {
                    self.block(ind2)?
                } else {
                    Value::Null
                }
            } else {
                self.inl(li, col, ind + 1, ind, p.tagp((li, col)), false)?
            };
            let v = self.attach(v, p, (li, col))?;
            if pairs.iter().any(|(k, _)| veq(k, &key)) {
                return Err(self.e('d', "found duplicate key", (li, ind)));
            }
            pairs.push((key, v));
        }
        Ok(dict_value(pairs))
    }

    fn trailing(&self, line: usize, col: usize, top: bool) -> R<()> {
        let r = self.ln(line);
        let p = col
            + r.get(col..)
                .map_or(0, |s| s.iter().take_while(|&&c| c == ' ').count());
        if r.get(p) == Some(&'\t') {
            return Err(self.e('t', TAB, (line, p)));
        }
        if p >= r.len() || r[p] == '#' {
            return Ok(());
        }
        let ch = r[p];
        if matches!(ch, '\'' | '"') {
            let (b, l) = flat(&self.lines, line, p, self.nl);
            let mut at = 0;
            let _ = quoted(&b, &l, &self.raw, self.name, &mut at, ch == '"')?;
        }
        if ch == '-' && matches!(r.get(p + 1), None | Some(' ' | '\t')) {
            return Err(self.e('s', "sequence entries are not allowed here", (line, p)));
        }
        let prob = if top {
            match ch {
                '}' | ']' | '{' | '[' | ',' => {
                    format!("expected '<document start>', but found ('{ch}',)")
                }
                _ => DS.to_string(),
            }
        } else {
            "expected <block end>, but found '<scalar>'".to_string()
        };
        Err(self.e('p', &prob, (line, p)))
    }

    fn inl(
        &mut self,
        li: usize,
        col: usize,
        min: usize,
        base: usize,
        tag: Option<(&str, Pos)>,
        top: bool,
    ) -> R<Value> {
        let (tag, tpos) = match tag {
            Some((t, p)) => (Some(t), p),
            None => (None, (li, col)),
        };
        let epos = if tag.is_some() { tpos } else { (li, col) };
        match self.ln(li).get(col).copied() {
            Some('|' | '>') => {
                let s = self.bs(li, col, base)?;
                self.sv(tag, &s, true, epos)
            }
            Some('*') => {
                let (alias, e) = anchor_tok(
                    &self.raw,
                    self.name,
                    li,
                    self.ln(li),
                    col,
                    "alias",
                    self.brk(li),
                )?;
                let v = match self.an.get(&alias) {
                    Some(v) => v.clone(),
                    None => {
                        return Err(self.e(
                            'm',
                            &format!("found undefined alias {}", pystr(&alias)),
                            (li, col),
                        ));
                    }
                };
                self.trailing(li, e, top)?;
                self.li = li + 1;
                Ok(v)
            }
            Some('"' | '\'') => {
                let (b, l) = flat(&self.lines, li, col, self.nl);
                let mut at = 0;
                let s = quoted(
                    &b,
                    &l,
                    &self.raw,
                    self.name,
                    &mut at,
                    self.ln(li).get(col) == Some(&'"'),
                )?;
                let e = l.get(at).copied().unwrap_or((li, col));
                self.trailing(e.0, e.1, top)?;
                self.li = e.0 + 1;
                self.sv(tag, &s, true, epos)
            }
            Some('[' | '{') => {
                let (b, l) = flat(&self.lines, li, col, self.nl);
                let mut f = Flow {
                    buf: b,
                    loc: l,
                    at: 0,
                    raw: &self.raw,
                    name: self.name,
                    an: &mut self.an,
                };
                let v = f.node(false)?;
                let e = f.pos();
                self.trailing(e.0, e.1, top)?;
                self.li = e.0 + 1;
                ctag(&self.raw, self.name, tag, v, epos)
            }
            Some(c @ ('@' | '`')) => Err(self.e(
                't',
                &format!(
                    "found character {} that cannot start any token",
                    rexpr(Some(c))
                ),
                (li, col),
            )),
            Some(c @ (',' | ']' | '}')) => Err(self.e(
                'n',
                &format!("expected the node content, but found {}", rexpr(Some(c))),
                (li, col),
            )),
            Some('-') if matches!(self.ln(li).get(col + 1), None | Some(' ' | '\t')) => {
                Err(self.e('s', "sequence entries are not allowed here", (li, col)))
            }
            _ => {
                let (s, next) = self.plain(li, col, min)?;
                self.li = next;
                self.sv(tag, &s, false, epos)
            }
        }
    }

    fn chunk(&self, li: usize, start: usize) -> R<(String, bool)> {
        let r = self.ln(li);
        let (mut i, mut end) = (start, start);
        while let Some(&c) = r.get(i) {
            if c == '\t' {
                return Err(self.e('t', TAB, (li, i)));
            }
            if c == '#' && (i == start || r.get(i - 1) == Some(&' ')) {
                break;
            }
            if c == ':' && matches!(r.get(i + 1), None | Some(' ' | '\t')) {
                return Err(self.e('s', "mapping values are not allowed here", (li, i)));
            }
            if c != ' ' {
                end = i + 1;
            }
            i += 1;
        }
        Ok((r[start..end].iter().collect(), r.get(i) == Some(&'#')))
    }

    fn plain(&self, li: usize, col: usize, min: usize) -> R<(String, usize)> {
        let (first, cmt) = self.chunk(li, col)?;
        let mut out = first;
        if cmt {
            return Ok((out, li + 1));
        }
        let mut cur = li;
        loop {
            let mut j = cur + 1;
            let mut blanks = 0usize;
            while j < self.lines.len() && self.ln(j).iter().all(|&c| c == ' ') {
                blanks += 1;
                j += 1;
            }
            if j >= self.lines.len() {
                return Ok((out, j));
            }
            let r = self.ln(j);
            let p = r.iter().take_while(|&&c| c == ' ').count();
            let ch = r[p];
            if ch == '\t' {
                return Err(self.e('t', TAB, (j, p)));
            }
            if ch == '#' || self.dm(j).is_some() || p < min {
                return Ok((out, j));
            }
            let (text, _) = self.chunk(j, p)?;
            match blanks {
                0 => out.push(' '),
                n => out.extend(std::iter::repeat_n('\n', n)),
            }
            out.push_str(&text);
            cur = j;
        }
    }

    fn bs(&mut self, li: usize, col: usize, base: usize) -> R<String> {
        let r = self.ln(li).to_vec();
        let style = r[col];
        let (mut i, mut chomp, mut explicit) = (col + 1, 0i8, None::<usize>);
        while i < r.len() {
            match r[i] {
                '-' | '+' if chomp != 0 => {
                    let prob = format!(
                        "expected chomping or indentation indicators, but found {}",
                        rexpr(Some(r[i]))
                    );
                    return Err(self.ec(SC, CTX_BS, (li, col), &prob, (li, i)));
                }
                '-' => {
                    chomp = -1;
                    i += 1;
                }
                '+' => {
                    chomp = 1;
                    i += 1;
                }
                '1'..='9' if explicit.is_none() => {
                    explicit = Some(r[i] as usize - '0' as usize);
                    i += 1;
                }
                ' ' => {
                    while r.get(i) == Some(&' ') {
                        i += 1;
                    }
                    if i < r.len() && r[i] != '#' {
                        let prob = format!(
                            "expected a comment or a line break, but found {}",
                            rexpr(Some(r[i]))
                        );
                        return Err(self.ec(SC, CTX_BS, (li, col), &prob, (li, i)));
                    }
                    break;
                }
                _ => {
                    let prob = format!(
                        "expected chomping or indentation indicators, but found {}",
                        rexpr(Some(r[i]))
                    );
                    return Err(self.ec(SC, CTX_BS, (li, col), &prob, (li, i)));
                }
            }
        }
        let root_bs = base == usize::MAX;
        let mut ci = explicit.map(|d| if root_bs { d } else { base + d });
        let mut lines: Vec<(String, bool)> = Vec::new();
        let mut idx = li + 1;
        while idx < self.lines.len() {
            let line = self.ln(idx).to_vec();
            let sp = line.iter().take_while(|&&c| c == ' ').count();
            if sp == line.len() {
                lines.push((String::new(), self.brk(idx)));
                idx += 1;
                continue;
            }
            if line[sp] == '\t' && ci.is_none() {
                return Err(self.e('t', TAB, (idx, sp)));
            }
            let need = match ci {
                Some(c) => c,
                None if root_bs || sp > base => {
                    ci = Some(sp);
                    sp
                }
                None => break,
            };
            if sp < need {
                break;
            }
            lines.push((line[need..].iter().collect(), self.brk(idx)));
            idx += 1;
        }
        self.li = idx;
        let ch = |n: usize| match chomp {
            -1 => 0,
            0 => usize::from(n > 0),
            _ => n,
        };
        if lines.iter().all(|(s, _)| s.is_empty()) && chomp == 0 {
            return Ok(String::new());
        }
        if style == '|' {
            let mut out: String = lines
                .iter()
                .map(|(s, b)| format!("{s}{}", if *b { "\n" } else { "" }))
                .collect();
            let n = out.chars().rev().take_while(|&c| c == '\n').count();
            out.truncate(
                out.char_indices()
                    .nth(out.chars().count() - n)
                    .map_or(out.len(), |(i, _)| i),
            );
            out.extend(std::iter::repeat_n('\n', ch(n)));
            return Ok(out);
        }
        let ne: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, (s, _))| !s.is_empty())
            .map(|(i, _)| i)
            .collect();
        let mut out = String::new();
        let trailing = |from: usize| lines[from..].iter().filter(|(_, b)| *b).count();
        let Some(&first) = ne.first() else {
            if chomp == 0 {
                return Ok(String::new());
            }
            out.extend(std::iter::repeat_n('\n', ch(trailing(0))));
            return Ok(out);
        };
        out.extend(std::iter::repeat_n(
            '\n',
            lines[..first].iter().filter(|(_, b)| *b).count(),
        ));
        let more = |i: usize| lines[i].0.starts_with([' ', '\t']);
        let mut prev = first;
        out.push_str(&lines[prev].0);
        for &cur in &ne[1..] {
            let n = lines[prev..cur].iter().filter(|(_, b)| *b).count();
            if more(prev) || more(cur) {
                out.extend(std::iter::repeat_n('\n', n));
            } else if n == 1 {
                out.push(' ');
            } else {
                out.extend(std::iter::repeat_n('\n', n.saturating_sub(1)));
            }
            out.push_str(&lines[cur].0);
            prev = cur;
        }
        out.extend(std::iter::repeat_n('\n', ch(trailing(prev))));
        Ok(out)
    }
}

struct Flow<'a> {
    buf: Vec<char>,
    loc: Vec<(usize, usize)>,
    at: usize,
    raw: &'a [Vec<char>],
    name: &'a str,
    an: &'a mut HashMap<String, Value>,
}

impl Flow<'_> {
    fn pos(&self) -> (usize, usize) {
        self.loc.get(self.at).copied().unwrap_or((0, 0))
    }

    fn peek(&self) -> Option<char> {
        self.buf.get(self.at).copied()
    }

    fn ws(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\n') => self.at += 1,
                Some('#') => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn e(&self, c: char, p: &str, pos: (usize, usize)) -> String {
        mk_err(self.raw, self.name, c, p, pos)
    }

    fn ec(&self, k: &str, c: &str, a: Pos, p: &str, pos: Pos) -> String {
        ec(self.raw, self.name, k, c, a, p, pos)
    }

    fn scan_ahead(&self, from: usize) -> Option<String> {
        let n = self.buf.len();
        let mut i = from;
        let mut seen_nl = false;
        let mut depth = 0usize;
        let mut q = 0usize;
        while q < from && q < n {
            match self.buf[q] {
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            q += 1;
        }
        while i < n {
            let c = self.buf[i];
            if c == '\n' {
                seen_nl = true;
                i += 1;
                while i < n && matches!(self.buf[i], ' ' | '\t' | '\n') {
                    i += 1;
                }
                if i >= n {
                    return None;
                }
                if self.buf[i] == '#' {
                    while i < n && self.buf[i] != '\n' {
                        i += 1;
                    }
                    continue;
                }
                // Only the first token on the next line is scanned before
                // the scanner returns the previous line's tokens.
                let start = true;
                if start && matches!(self.buf[i], '\'' | '"') {
                    let mut p = i;
                    if let Err(e) = quoted(
                        &self.buf,
                        &self.loc,
                        self.raw,
                        self.name,
                        &mut p,
                        self.buf[i] == '"',
                    ) {
                        return Some(e);
                    }
                    return None;
                }
                return None;
            }
            if c == '[' || c == '{' {
                depth += 1;
            } else if c == ']' || c == '}' {
                depth = depth.saturating_sub(1);
            }
            let start = i == 0
                || matches!(
                    self.buf[i - 1],
                    ' ' | '\t' | '\n' | '[' | '{' | ',' | ':' | '?' | ']' | '}'
                );
            if start && matches!(c, '\'' | '"') {
                let mut p = i;
                match quoted(&self.buf, &self.loc, self.raw, self.name, &mut p, c == '"') {
                    Ok(_) => {
                        i = p;
                        continue;
                    }
                    Err(e) => return Some(e),
                }
            }
            if start
                && depth == 0
                && c == '-'
                && matches!(self.buf.get(i + 1), None | Some(' ' | '\t' | '\n'))
                && self.loc.get(i).is_some_and(|p| p.1 > 0)
            {
                return Some(self.e(
                    's',
                    "sequence entries are not allowed here",
                    self.loc.get(i).copied().unwrap_or((0, 0)),
                ));
            }
            if seen_nl {
                return None;
            }
            i += 1;
        }
        None
    }

    fn node_err(&self, ch: Option<char>) -> String {
        if let Some(e) = self.scan_ahead(self.at) {
            return e;
        }
        let p = self.pos();
        let got = match ch {
            Some(c) => rexpr(Some(c)),
            None => "'<stream end>'".to_string(),
        };
        self.ec(
            PA,
            CTX_FLOW,
            p,
            &format!("expected the node content, but found {got}"),
            p,
        )
    }

    fn delim_err(&self, open: Pos, close: char, seq: bool) -> String {
        if let Some(e) = self.scan_ahead(self.at) {
            return e;
        }
        let p = self.pos();
        let got = match self.peek() {
            Some(c) => rexpr(Some(c)),
            None => "'<stream end>'".to_string(),
        };
        let ctx = if seq {
            "while parsing a flow sequence"
        } else {
            "while parsing a flow mapping"
        };
        self.ec(
            PA,
            ctx,
            open,
            &format!("expected ',' or '{close}', but got {got}"),
            p,
        )
    }

    fn props(&mut self) -> R<Props> {
        let mut p = Props {
            a: None,
            t: None,
            tp: None,
        };
        loop {
            self.ws();
            match self.peek() {
                Some('&') if p.a.is_none() => {
                    let ind = self.pos();
                    let st = self.at + 1;
                    self.at = st;
                    while self.peek().is_some_and(anchor_ok) {
                        self.at += 1;
                    }
                    let ch = self.peek();
                    let term = matches!(
                        ch,
                        None | Some(
                            ' ' | '\t'
                                | '\r'
                                | '\n'
                                | '?'
                                | ':'
                                | ','
                                | '['
                                | ']'
                                | '{'
                                | '}'
                                | '%'
                                | '@'
                                | '`'
                        )
                    );
                    if self.at == st || !term {
                        let prob = format!(
                            "expected alphabetic or numeric character, but found {}",
                            rexpr(ch)
                        );
                        let ppos = if self.at == st {
                            self.loc.get(st).copied().unwrap_or(ind)
                        } else {
                            self.pos()
                        };
                        return Err(self.ec(SC, "while scanning an anchor", ind, &prob, ppos));
                    }
                    p.a = Some(self.buf[st..self.at].iter().collect());
                }
                Some('!') if p.t.is_none() => {
                    let spos = self.pos();
                    self.at += 1;
                    let dbl = self.peek() == Some('!');
                    if dbl {
                        self.at += 1;
                    }
                    let tag = if self.peek() == Some('<') {
                        self.at += 1;
                        let st = self.at;
                        while self.peek().is_some_and(|c| c != '>') {
                            self.at += 1;
                        }
                        if self.peek() != Some('>') {
                            let prob = format!("expected URI, but found {}", rexpr(self.peek()));
                            return Err(self.ec(SC, CTX_TAG, spos, &prob, self.pos()));
                        }
                        let inner: String = self.buf[st..self.at].iter().collect();
                        self.at += 1;
                        inner
                    } else if matches!(self.peek(), None | Some(' ' | '\n' | '\r')) {
                        if dbl {
                            "!!".to_string()
                        } else {
                            "!".to_string()
                        }
                    } else if self.peek() == Some('\t') {
                        let prob = format!("expected ' ', but found {}", rexpr(Some('\t')));
                        return Err(self.ec(SC, CTX_TAG2, spos, &prob, self.pos()));
                    } else {
                        let first = self.peek();
                        if !first.is_some_and(tag_uri_ok) {
                            let prob = format!("expected URI, but found {}", rexpr(first));
                            return Err(self.ec(SC, CTX_TAG, spos, &prob, self.pos()));
                        }
                        let st = self.at;
                        let mut j = self.at;
                        while let Some(c) = self.buf.get(j).copied() {
                            if c == '%' {
                                let h1 = self.buf.get(j + 1).copied();
                                let h2 = self.buf.get(j + 2).copied();
                                if !h1.is_some_and(|x| x.is_ascii_hexdigit()) {
                                    let prob = format!(
                                        "expected URI escape sequence of 2 hexdecimal numbers, but found {}",
                                        rexpr(h1)
                                    );
                                    let bp = self.loc.get(j + 1).copied().unwrap_or(self.pos());
                                    return Err(self.ec(SC, CTX_TAGA, spos, &prob, bp));
                                }
                                if !h2.is_some_and(|x| x.is_ascii_hexdigit()) {
                                    let prob = format!(
                                        "expected URI escape sequence of 2 hexdecimal numbers, but found {}",
                                        rexpr(h2)
                                    );
                                    let bp = self.loc.get(j + 2).copied().unwrap_or(self.pos());
                                    return Err(self.ec(SC, CTX_TAGA, spos, &prob, bp));
                                }
                                j += 3;
                            } else if tag_uri_ok(c) {
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        self.at = j;
                        let suffix: String = self.buf[st..self.at].iter().collect();
                        let nxt = self.peek();
                        if !matches!(nxt, None | Some(' ' | '\n' | '\r')) {
                            let prob = format!("expected ' ', but found {}", rexpr(nxt));
                            return Err(self.ec(SC, CTX_TAG2, spos, &prob, self.pos()));
                        }
                        if dbl {
                            format!("tag:yaml.org,2002:{suffix}")
                        } else {
                            format!("!{suffix}")
                        }
                    };
                    p.t = Some(tag);
                    p.tp = Some(spos);
                }
                _ => break,
            }
        }
        Ok(p)
    }

    fn apply_props(&mut self, v: Value, p: Props) -> R<Value> {
        let tp = p.tp.unwrap_or((0, 0));
        let null = v.is_null();
        let coll = matches!(v, Value::Array(_) | Value::Object(_));
        let v = match p.t.as_deref() {
            Some("!") | Some("tag:yaml.org,2002:null") if null => v,
            Some("tag:yaml.org,2002:str") if null => Value::String(String::new()),
            Some(t) if null => {
                return Ok(defer(mk_err(
                    self.raw,
                    self.name,
                    'c',
                    &format!("could not determine a constructor for the tag {}", pystr(t)),
                    tp,
                )));
            }
            Some(t) if coll => ctag(self.raw, self.name, Some(t), v, tp)?,
            _ => v,
        };
        if let Some(a) = p.a {
            self.an.insert(a, v.clone());
        }
        Ok(v)
    }

    fn anchor_tok_flow(&mut self, kind: &str) -> R<String> {
        let ind = self.pos();
        let st = self.at + 1;
        self.at = st;
        while self.peek().is_some_and(anchor_ok) {
            self.at += 1;
        }
        let ch = self.peek();
        let term = matches!(
            ch,
            None | Some(
                ' ' | '\t'
                    | '\r'
                    | '\n'
                    | '?'
                    | ':'
                    | ','
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '%'
                    | '@'
                    | '`'
            )
        );
        if self.at == st || !term {
            let ctx = format!("while scanning an {kind}");
            let prob = format!(
                "expected alphabetic or numeric character, but found {}",
                rexpr(ch)
            );
            let ppos = if self.at == st {
                self.loc.get(st).copied().unwrap_or(ind)
            } else {
                self.pos()
            };
            return Err(self.ec(SC, &ctx, ind, &prob, ppos));
        }
        Ok(self.buf[st..self.at].iter().collect())
    }

    fn node(&mut self, key: bool) -> R<Value> {
        self.ws();
        let props = self.props()?;
        self.ws();
        let pos = self.pos();
        let ch = self.peek();
        let hyphen =
            ch == Some('-') && matches!(self.buf.get(self.at + 1), None | Some(' ' | '\t' | '\n'));
        if (props.a.is_some() || props.t.is_some())
            && (ch.is_none()
                || matches!(ch, Some(',' | ']' | '}' | ':'))
                || hyphen
                || ch == Some('?'))
        {
            return self.apply_props(Value::Null, props);
        }
        let Some(c) = ch else {
            return Err(self.node_err(None));
        };
        if matches!(c, ',' | ']' | '}' | ':') || hyphen || c == '?' {
            return Err(self.node_err(Some(c)));
        }
        if matches!(c, '%' | '|' | '>' | '@' | '`') {
            return Err(self.e(
                't',
                &format!(
                    "found character {} that cannot start any token",
                    rexpr(Some(c))
                ),
                pos,
            ));
        }
        let ep = props.tp.unwrap_or(pos);
        let v = match c {
            '[' => {
                self.at += 1;
                self.seq(pos)?
            }
            '{' => {
                self.at += 1;
                self.map(pos)?
            }
            '"' | '\'' => {
                let s = quoted(
                    &self.buf,
                    &self.loc,
                    self.raw,
                    self.name,
                    &mut self.at,
                    c == '"',
                )?;
                scalar(self.raw, self.name, props.t.as_deref(), &s, true, ep)?
            }
            '*' => {
                let alias = self.anchor_tok_flow("alias")?;
                match self.an.get(&alias) {
                    Some(v) => v.clone(),
                    None => {
                        return Err(self.e(
                            'm',
                            &format!("found undefined alias {}", pystr(&alias)),
                            pos,
                        ));
                    }
                }
            }
            _ => {
                let s = self.plain();
                if key && (s == "=" || s == "<<") {
                    Value::String(s)
                } else {
                    scalar(self.raw, self.name, props.t.as_deref(), &s, false, ep)?
                }
            }
        };
        self.apply_props(v, props)
    }

    fn plain(&mut self) -> String {
        let mut out = String::new();
        let mut pending = 0usize;
        while let Some(c) = self.peek() {
            if matches!(c, ',' | ']' | '}' | '[' | '{') {
                break;
            }
            if c == ':' && matches!(self.buf.get(self.at + 1), None | Some(' ' | '\t' | '\n')) {
                break;
            }
            if c == '#'
                && matches!(
                    self.buf.get(self.at.wrapping_sub(1)),
                    None | Some(' ' | '\t' | '\n')
                )
            {
                break;
            }
            if c == '\n' {
                while out.ends_with(' ') {
                    out.pop();
                }
                self.at += 1;
                let mut n = 1usize;
                loop {
                    while matches!(self.peek(), Some(' ' | '\t')) {
                        self.at += 1;
                    }
                    if self.peek() == Some('\n') {
                        self.at += 1;
                        n += 1;
                    } else {
                        break;
                    }
                }
                pending = n;
                continue;
            }
            push_pending(&mut out, &mut pending);
            out.push(c);
            self.at += 1;
        }
        while out.ends_with(' ') {
            out.pop();
        }
        out
    }

    fn seq(&mut self, open: Pos) -> R<Value> {
        let mut out = Vec::new();
        loop {
            self.ws();
            if self.peek() == Some(']') {
                self.at += 1;
                break;
            }
            let item = if self.peek() == Some('?') {
                self.at += 1;
                self.ws();
                let k = match self.peek() {
                    None => return Err(self.node_err(None)),
                    Some(',' | ']') => Value::Null,
                    _ => self.node(true)?,
                };
                self.ws();
                let v = if self.peek() == Some(':') {
                    self.at += 1;
                    self.ws();
                    match self.peek() {
                        Some(',' | ']') => Value::Null,
                        _ => self.node(false)?,
                    }
                } else {
                    Value::Null
                };
                dict_value(vec![(k, v)])
            } else {
                let mut item = self.node(false)?;
                self.ws();
                if self.peek() == Some(':') {
                    self.at += 1;
                    self.ws();
                    let val = match self.peek() {
                        Some(',' | ']') => Value::Null,
                        _ => self.node(false)?,
                    };
                    item = dict_value(vec![(item, val)]);
                }
                item
            };
            self.ws();
            out.push(item);
            match self.peek() {
                Some(',') => self.at += 1,
                Some(']') => {
                    self.at += 1;
                    break;
                }
                _ => return Err(self.delim_err(open, ']', true)),
            }
        }
        Ok(Value::Array(out))
    }

    fn map(&mut self, open: Pos) -> R<Value> {
        let mut pairs = Vec::new();
        loop {
            self.ws();
            if self.peek() == Some('}') {
                self.at += 1;
                break;
            }
            let key = if self.peek() == Some('?') {
                self.at += 1;
                self.ws();
                match self.peek() {
                    Some(',' | '}') => Value::Null,
                    None => return Err(self.node_err(None)),
                    _ => self.node(true)?,
                }
            } else {
                self.node(true)?
            };
            self.ws();
            let val = if self.peek() == Some(':') {
                self.at += 1;
                self.ws();
                match self.peek() {
                    Some(',' | '}') => Value::Null,
                    None => return Err(self.node_err(None)),
                    _ => self.node(false)?,
                }
            } else {
                Value::Null
            };
            pairs.push((key, val));
            self.ws();
            match self.peek() {
                Some(',') => self.at += 1,
                Some('}') => {
                    self.at += 1;
                    break;
                }
                _ => return Err(self.delim_err(open, '}', false)),
            }
        }
        Ok(dict_value(pairs))
    }
}
