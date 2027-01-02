//! Token-to-word assembly, script-aware subword unit splitting, word span timing, and punctuation/quote formatting.

use crate::model::{LangInfo, Token, Units};

/// A word with emission timestamps (`t`..`te` in seconds; `tw`: last alphanumeric token), log-probability,
/// per-token byte offsets, and `join` flag (true = no leading space).
#[derive(Clone, Debug, Default)]
pub struct W {
    pub w: String,
    pub t: f64,
    pub te: f64,
    pub tw: f64,
    pub lp: f32,
    pub ts: Vec<(usize, f64)>,
    pub join: bool,
}

/// End-of-utterance token ID (not emitted as text).
pub const EOU_TOKEN: u32 = 12;

/// Transducer emission lag (s) measured against reference word boundaries.
const LAG: f64 = 0.32;

/// Pieces -> words; `"▁"` starts a word, punctuation sticks to the preceding word.
pub fn words(pieces: &[String], tk: &[Token], t0: f64) -> Vec<W> {
    let mut out: Vec<W> = Vec::new();
    for k in tk.iter().filter(|k| k.id != EOU_TOKEN) {
        let p = pieces.get(k.id as usize).map_or("", String::as_str);
        let t = t0 + k.frame as f64 * 0.04;
        match out.last_mut() {
            Some(last) if !p.starts_with('▁') => {
                last.ts.push((last.w.len(), t));
                last.w.push_str(p);
                last.te = t;
                if p.chars().any(char::is_alphanumeric) {
                    last.tw = t;
                }
                last.lp = k.logp;
            }
            _ => out.push(W {
                w: p.replace('▁', ""),
                t,
                te: t,
                tw: t,
                lp: k.logp,
                ts: vec![(0, t)],
                join: false,
            }),
        }
    }
    out.retain(|w| !w.w.is_empty());
    out
}

fn unspaced(c: char) -> bool {
    let spaced =
        matches!(c, '\u{3130}'..='\u{318F}' | '\u{A960}'..='\u{A97F}' | '\u{AC00}'..='\u{D7FF}');
    c.is_alphabetic()
        && (matches!(c, '\u{0E00}'..='\u{0EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}')
            || (wide(c) && !spaced))
}

fn sign(c: char) -> bool {
    matches!(c, '\u{0E30}'..='\u{0E3A}' | '\u{0E45}'..='\u{0E4E}' | '\u{0EB0}'..='\u{0EBD}' | '\u{0EC6}'..='\u{0ECE}'
        | '\u{102B}'..='\u{103E}' | '\u{1056}'..='\u{1059}' | '\u{105E}'..='\u{1060}' | '\u{1062}'..='\u{1064}'
        | '\u{1067}'..='\u{106D}' | '\u{1071}'..='\u{1074}' | '\u{1082}'..='\u{108D}' | '\u{17B4}'..='\u{17D3}')
}

/// Keep words starting at `t0` (s) or later, cutting unspaced-script phrases at the first token >= `t0`.
pub fn since(ws: Vec<W>, t0: f64) -> Vec<W> {
    let cut = |w: W| {
        if w.t >= t0 {
            return Some(w);
        }
        let &(b, t) = w.ts.iter().find(|&&(b, t)| {
            let (p, c) = (w.w[..b].chars().next_back(), w.w[b..].chars().next());
            t >= t0
                && c.is_some_and(|c| {
                    c.is_alphanumeric() && !sign(c) && (unspaced(c) || p.is_some_and(unspaced))
                })
                && p != Some('\u{17D2}')
        })?;
        let ts =
            w.ts.iter()
                .filter(|x| x.0 >= b)
                .map(|x| (x.0 - b, x.1))
                .collect();
        Some(W {
            w: w.w[b..].into(),
            t,
            ts,
            join: true,
            ..w
        })
    };
    ws.into_iter().filter_map(cut).collect()
}

pub fn units(ws: Vec<W>, mode: Units) -> Vec<W> {
    match mode {
        Units::Word => ws,
        Units::Char => {
            let mut out = Vec::with_capacity(ws.len());
            for w in ws {
                if w.w.chars().any(wide) {
                    char_units(w, &mut out);
                } else {
                    out.push(w);
                }
            }
            out
        }
        Units::Khmer => khmer_units(ws),
    }
}

fn khmer_units(ws: Vec<W>) -> Vec<W> {
    let khmer = |c: char| ('\u{1780}'..='\u{17FF}').contains(&c);
    let latin = |c: char| c.is_ascii_alphanumeric() || (c.is_alphabetic() && !khmer(c));
    let mut out = Vec::with_capacity(ws.len());
    for w in ws {
        if !w.w.chars().any(khmer) {
            out.push(w);
            continue;
        }
        let ch: Vec<(usize, char)> = w.w.char_indices().collect();
        let mut cl: Vec<(usize, usize)> = Vec::new();
        let mut a = 0;
        for i in 1..=ch.len() {
            let new = i == ch.len() || {
                let (c, p) = (ch[i].1, ch[i - 1].1);
                p != '\u{17D2}'
                    && match c {
                        '\u{1780}'..='\u{17B3}' => true,
                        c if latin(c) => !(latin(p) || matches!(p, '.' | ',' | ':' | '\'' | '-')),
                        '«' | '(' | '"' | '“' => true,
                        _ => false,
                    }
            };
            if new {
                cl.push((a, i));
                a = i;
            }
        }
        let bare = |(x, y): (usize, usize)| {
            ('\u{1780}'..='\u{17A2}').contains(&ch[x].1)
                && ch[x + 1..y]
                    .iter()
                    .all(|&(_, c)| matches!(c, '\u{17C9}'..='\u{17D1}' | '\u{17D3}' | '\u{17DD}'))
        };
        let has = |(x, y): (usize, usize), c: char| ch[x..y].iter().any(|&(_, d)| d == c);
        let mut fin: Vec<bool> = cl.iter().map(|&r| has(r, '\u{17CB}')).collect();
        let mut keep = vec![true; cl.len()];
        for i in (1..cl.len()).rev() {
            let before_sub = cl
                .get(i + 1)
                .is_some_and(|&r| keep[i + 1] && has(r, '\u{17D2}'));
            let own = before_sub && bare(cl[i - 1]) && !has(cl[i], '\u{17CB}');
            if keep[i]
                && bare(cl[i])
                && !own
                && !fin[i - 1]
                && khmer(ch[cl[i - 1].1 - 1].1)
                && !matches!(ch[cl[i - 1].1 - 1].1, '\u{17D4}'..='\u{17DC}')
            {
                cl[i - 1].1 = cl[i].1;
                fin[i - 1] = true;
                keep[i] = false;
            }
        }
        let time = |bt: usize| {
            w.ts.iter()
                .rev()
                .find(|(o, _)| *o <= bt)
                .map_or(w.t, |x| x.1)
        };
        for (k, &(x, y)) in cl.iter().enumerate().filter(|(i, _)| keep[*i]) {
            let (b0, b1) = (ch[x].0, ch[y - 1].0);
            let end = if y < ch.len() { ch[y].0 } else { w.w.len() };
            let (t, te) = (time(b0), time(b1));
            out.push(W {
                w: w.w[b0..end].into(),
                t,
                te,
                tw: te,
                lp: w.lp,
                ts: vec![(0, t)],
                join: k > 0 || w.join,
            });
        }
    }
    out
}

fn wide(c: char) -> bool {
    c >= '\u{2E80}' && c.is_alphabetic()
}

fn char_units(w: W, out: &mut Vec<W>) {
    let ch: Vec<(usize, char)> = w.w.char_indices().collect();
    let run = |c: char| c.is_alphanumeric() && !wide(c);
    let opening = |c: char| matches!(c, '«' | '“' | '「' | '『' | '《' | '(' | '（' | '"');
    let mut cl: Vec<(usize, usize)> = Vec::new();
    let mut a = 0;
    for i in 1..=ch.len() {
        let new = i == ch.len() || {
            let (c, p) = (ch[i].1, ch[i - 1].1);
            !opening(p)
                && (wide(c)
                    || opening(c)
                    || (run(c) && !(run(p) || matches!(p, '.' | ',' | ':' | '\'' | '-' | '%'))))
        };
        if new {
            cl.push((a, i));
            a = i;
        }
    }
    let time = |bt: usize| {
        w.ts.iter()
            .rev()
            .find(|(o, _)| *o <= bt)
            .map_or(w.t, |x| x.1)
    };
    for (k, &(x, y)) in cl.iter().enumerate() {
        let (b0, b1) = (ch[x].0, ch[y - 1].0);
        let end = if y < ch.len() { ch[y].0 } else { w.w.len() };
        let (t, te) = (time(b0), time(b1));
        out.push(W {
            w: w.w[b0..end].into(),
            t,
            te,
            tw: te,
            lp: w.lp,
            ts: vec![(0, t)],
            join: k > 0 || w.join,
        });
    }
}

/// Compute output word `(start, end)` spans in seconds from emission times and VAD flags.
pub fn spans(ws: &[W], mut from: f64, voiced: impl Fn(i64) -> Option<bool>) -> Vec<(f32, f32)> {
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(ws.len());
    for w in ws {
        let a0 = (((w.t - LAG) / 0.04).round() as i64).max((from / 0.04).round() as i64);
        let mut b = ((w.tw.max(w.t) + 0.04 - LAG) / 0.04).round() as i64;
        let mut a = a0;
        b = b.max(a + 1);
        while b - a > 1 && voiced(a) == Some(false) {
            a += 1;
        }
        while b - a > 1 && voiced(b - 1) == Some(false) {
            b -= 1;
        }
        out.push((a, b));
        from = b as f64 * 0.04;
    }
    for i in 1..out.len() {
        if out[i].0 - out[i - 1].1 <= 3 {
            out[i - 1].1 = out[i].0;
        }
    }
    out.into_iter()
        .map(|(a, b)| ((a as f64 * 0.04) as f32, (b as f64 * 0.04) as f32))
        .collect()
}

pub fn heard_until(w: &mut W, t: f64) {
    w.tw = w.tw.max(t + LAG - 0.04);
}

pub fn is_end(w: &str, lang: &LangInfo) -> bool {
    let w = w.strip_suffix(['"', '»']).unwrap_or(w);
    w.ends_with(['.', '?', '!', '…', '។', '؟'])
        || w.chars().next_back().is_some_and(|c| lang.ends.contains(c))
}

pub fn end_mark(lang: &LangInfo) -> char {
    lang.full_stop
}

pub fn show_quotes(w: String, lang: &LangInfo) -> String {
    match lang.quotes {
        Some((a, b)) if w.contains(['«', '»']) => w
            .replace('«', a.encode_utf8(&mut [0; 4]))
            .replace('»', b.encode_utf8(&mut [0; 4])),
        _ => w,
    }
}

pub fn trim_trail<'a>(w: &'a str, lang: &LangInfo) -> &'a str {
    w.trim_end_matches(|c: char| {
        matches!(c, ',' | ';' | ':' | '—' | '–' | '-' | '،' | '؛') || lang.trim.contains(c)
    })
}

pub fn cap(w: &str) -> String {
    match w.char_indices().find(|(_, c)| c.is_alphanumeric()) {
        Some((i, c)) if c.is_alphabetic() => {
            let mut s = String::from(&w[..i]);
            s.extend(c.to_uppercase());
            s.push_str(&w[i + c.len_utf8()..]);
            s
        }
        _ => w.into(),
    }
}

pub fn norm(w: &str) -> String {
    w.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

pub fn balance_quotes(ws: Vec<W>) -> Vec<W> {
    let edge = |s: &str, front: bool| -> usize {
        if front {
            s.char_indices()
                .find(|(_, c)| c.is_alphanumeric())
                .map_or(s.len(), |(i, _)| i)
        } else {
            s.len()
                - s.char_indices()
                    .rev()
                    .find(|(_, c)| c.is_alphanumeric())
                    .map_or(0, |(i, c)| i + c.len_utf8())
        }
    };
    let mut out: Vec<W> = ws
        .into_iter()
        .map(|mut w| {
            let n = edge(&w.w, true);
            w.w = format!("{}{}", w.w[..n].replace('»', "«"), &w.w[n..]);
            let n = w.w.len() - edge(&w.w, false);
            w.w = format!("{}{}", &w.w[..n], w.w[n..].replace('«', "»"));
            w
        })
        .collect();
    let mut open = Vec::new();
    for (i, w) in out.iter_mut().enumerate() {
        let mut t = String::with_capacity(w.w.len());
        for c in w.w.chars() {
            match c {
                '«' => {
                    open.push(i);
                    t.push(c);
                }
                '»' => {
                    if open.pop().is_some() {
                        t.push(c);
                    }
                }
                c => t.push(c),
            }
        }
        w.w = t;
    }
    for i in open {
        if let Some(k) = out[i].w.rfind('«') {
            out[i].w.replace_range(k..k + '«'.len_utf8(), "");
        }
    }
    out.retain(|w| !w.w.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bq(s: &str) -> String {
        let ws = s
            .split(' ')
            .map(|w| W {
                w: w.into(),
                ..W::default()
            })
            .collect();
        balance_quotes(ws)
            .iter()
            .map(|w| w.w.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn since_cuts_an_unspaced_phrase() {
        let w = |p: [&str; 3]| W {
            w: p.concat(),
            t: 1.0,
            te: 2.0,
            tw: 2.0,
            ts: vec![(0, 1.0), (p[0].len(), 1.6), (p[0].len() + p[1].len(), 2.0)],
            ..W::default()
        };
        let left = |p, t0| since(vec![w(p)], t0).pop().map(|w| (w.w, w.t, w.join));
        assert_eq!(
            left(["แล้ว", "ลูก", "เห็บ"], 1.5),
            Some(("ลูกเห็บ".into(), 1.6, true))
        );
        assert_eq!(
            left(["我", "哋", "去"], 1.9),
            Some(("去".into(), 2.0, true))
        );
        assert_eq!(
            left(["我", "哋", "去"], 0.9),
            Some(("我哋去".into(), 1.0, false))
        );
        assert_eq!(left(["我", "哋", "去"], 2.1), None);
        assert_eq!(
            left(["ก", "ิน", "ข้าว"], 1.5),
            Some(("ข้าว".into(), 2.0, true))
        );
        assert_eq!(left(["我", "哋", "。"], 1.9), None);
        assert_eq!(left(["spa", "zier", "en"], 1.5), None);
        assert_eq!(left(["안", "녕", "하"], 1.5), None);
        let u = units(since(vec![w(["我", "哋", "去"])], 1.5), Units::Char);
        assert_eq!(
            u.iter().map(|w| (w.w.as_str(), w.t)).collect::<Vec<_>>(),
            [("哋", 1.6), ("去", 2.0)]
        );
    }

    #[test]
    fn quotes() {
        assert_eq!(bq("Проект «Кто сверху"), "Проект Кто сверху");
        assert_eq!(bq("Фильм Одиссея» собрал"), "Фильм Одиссея собрал");
        assert_eq!(bq("фильм »Одиссея« собрал"), "фильм «Одиссея» собрал");
        assert_eq!(bq("«Да», сказал он"), "«Да», сказал он");
        assert_eq!(bq("сказал « да"), "сказал да");
    }

    #[test]
    fn caps() {
        assert_eq!(cap("20th"), "20th");
        assert_eq!(cap("«привет»"), "«Привет»");
        let ru = LangInfo::new("ru");
        assert!(is_end("конец.»", &ru) && is_end("да?", &ru) && !is_end("так,", &ru));
        let mut zh = LangInfo::new("zh");
        zh.ends = "。？！".into();
        zh.trim = "，、；：".into();
        assert!(
            is_end("好的。", &zh) && !is_end("好的。", &ru) && trim_trail("然后，", &zh) == "然后"
        );
    }
}
