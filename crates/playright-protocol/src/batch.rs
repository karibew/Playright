use serde::{Deserialize, Serialize};

use crate::{
    CheckOpts, ClickOpts, EngineKind, EvalOpts, FillOpts, HoverOpts, MouseButton, OpenOpts,
    PressOpts, ScrollDirection, ScrollOpts, SelectOpts, TypeOpts, WaitOpts,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum BatchStep {
    Open(OpenOpts),
    Click(ClickOpts),
    Fill(FillOpts),
    Type(TypeOpts),
    Press(PressOpts),
    Select(SelectOpts),
    Check(CheckOpts),
    Hover(HoverOpts),
    Scroll(ScrollOpts),
    Wait(WaitOpts),
    AuthUse { name: String },
    Eval(EvalOpts),
}

pub fn parse_batch_step(input: &str) -> Result<BatchStep, String> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed
        .strip_prefix("eval")
        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
    {
        return parse_eval_raw(rest);
    }

    let tokens = split_batch_tokens(input)?;
    if tokens.is_empty() {
        return Err("empty batch step".to_string());
    }

    let verb = tokens[0].as_str();
    let args = &tokens[1..];

    match verb {
        "open" => parse_open(args),
        "click" => parse_click(args, false),
        "dblclick" => parse_click(args, true),
        "fill" => parse_fill(args),
        "type" => parse_type(args),
        "press" => parse_press(args),
        "select" => parse_select(args),
        "check" => parse_check(args, true),
        "uncheck" => parse_check(args, false),
        "hover" => parse_hover(args),
        "scroll" => parse_scroll(args),
        "wait" => parse_wait(args),
        "auth" => parse_auth(args),
        other => Err(format!("unsupported batch step verb: '{other}'")),
    }
}

fn parse_open(args: &[String]) -> Result<BatchStep, String> {
    let mut url: Option<String> = None;
    let mut as_profile: Option<String> = None;
    let mut engine: Option<EngineKind> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--as" => {
                i += 1;
                as_profile = Some(args.get(i).ok_or("--as requires a profile name")?.clone());
            }
            "--engine" => {
                i += 1;
                let eng = args
                    .get(i)
                    .ok_or("--engine requires chromium, webkit, or ios-safari")?;
                engine = Some(match eng.as_str() {
                    "chromium" => EngineKind::Chromium,
                    "webkit" => EngineKind::WebKit,
                    "ios-safari" | "ios" => EngineKind::IosSafari,
                    other => return Err(format!("invalid --engine in batch step: {other}")),
                });
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag for open: {flag}")),
            val => {
                if url.is_some() {
                    return Err(format!("unexpected extra positional argument: {val}"));
                }
                url = Some(val.to_string());
            }
        }
        i += 1;
    }
    Ok(BatchStep::Open(OpenOpts {
        wait_until: None,
        referer: None,
        url: url.ok_or("open requires <url>")?,
        engine,
        as_profile,
        viewport: None,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_click(args: &[String], dbl_default: bool) -> Result<BatchStep, String> {
    let mut target: Option<String> = None;
    let mut button = MouseButton::Left;
    let mut dbl = dbl_default;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--button" => {
                i += 1;
                let b = args.get(i).ok_or("--button requires value")?;
                button = match b.as_str() {
                    "left" => MouseButton::Left,
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    other => return Err(format!("invalid mouse button: {other}")),
                };
            }
            "--dbl" => dbl = true,
            "--force" => force = true,
            flag if flag.starts_with("--") => return Err(format!("unknown flag for click: {flag}")),
            val => {
                if target.is_some() {
                    return Err(format!("unexpected extra positional argument: {val}"));
                }
                target = Some(val.to_string());
            }
        }
        i += 1;
    }
    Ok(BatchStep::Click(ClickOpts {
        target: target.ok_or("click requires <target>")?,
        button,
        click_count: if dbl { 2 } else { 1 },
        force,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_fill(args: &[String]) -> Result<BatchStep, String> {
    let mut positionals = Vec::new();
    let mut clear = true;
    let mut after_double_dash = false;
    for arg in args {
        if after_double_dash {
            positionals.push(arg.clone());
            continue;
        }
        match arg.as_str() {
            "--" => after_double_dash = true,
            "--no-clear" | "--clear=false" => clear = false,
            "--clear" | "--clear=true" => clear = true,
            flag if flag.starts_with("--") => {
                if positionals.len() == 1 {
                    positionals.push(flag.to_string());
                } else {
                    return Err(format!("unknown flag for fill: {flag}"));
                }
            }
            val => positionals.push(val.to_string()),
        }
    }
    if positionals.len() != 2 {
        return Err("fill requires <target> <value>".to_string());
    }
    Ok(BatchStep::Fill(FillOpts {
        target: positionals.remove(0),
        value: positionals.remove(0),
        clear,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_type(args: &[String]) -> Result<BatchStep, String> {
    let mut positionals = Vec::new();
    let mut delay_ms = 0u64;
    let mut after_double_dash = false;
    let mut i = 0;
    while i < args.len() {
        if after_double_dash {
            positionals.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => after_double_dash = true,
            "--delay" => {
                i += 1;
                let v = args.get(i).ok_or("--delay requires ms")?;
                delay_ms = v.parse().map_err(|_| format!("invalid --delay '{v}'"))?;
            }
            flag if flag.starts_with("--") => {
                if positionals.len() == 1 {
                    positionals.push(flag.to_string());
                } else {
                    return Err(format!("unknown flag for type: {flag}"));
                }
            }
            val => positionals.push(val.to_string()),
        }
        i += 1;
    }
    if positionals.len() != 2 {
        return Err("type requires <target> <text>".to_string());
    }
    Ok(BatchStep::Type(TypeOpts {
        target: positionals.remove(0),
        text: positionals.remove(0),
        delay_ms,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_press(args: &[String]) -> Result<BatchStep, String> {
    let mut key: Option<String> = None;
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => {
                i += 1;
                target = Some(args.get(i).ok_or("--target requires <ref>")?.clone());
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag for press: {flag}")),
            val => {
                if key.is_some() {
                    return Err(format!("unexpected extra positional argument: {val}"));
                }
                key = Some(val.to_string());
            }
        }
        i += 1;
    }
    Ok(BatchStep::Press(PressOpts {
        key: key.ok_or("press requires <key>")?,
        target,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
        settle_mode: None,
    }))
}

fn parse_select(args: &[String]) -> Result<BatchStep, String> {
    let mut positionals = Vec::new();
    let mut after_double_dash = false;
    for arg in args {
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && positionals.is_empty() && arg.starts_with("--") {
            return Err(format!("unknown flag for select: {arg}"));
        }
        positionals.push(arg.clone());
    }
    if positionals.len() != 2 {
        return Err("select requires <target> <value_or_label>".to_string());
    }
    Ok(BatchStep::Select(SelectOpts {
        target: positionals.remove(0),
        value: positionals.remove(0),
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_check(args: &[String], checked: bool) -> Result<BatchStep, String> {
    if args.len() != 1 {
        return Err("check/uncheck requires <target>".to_string());
    }
    Ok(BatchStep::Check(CheckOpts {
        target: args[0].clone(),
        checked,
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_hover(args: &[String]) -> Result<BatchStep, String> {
    if args.len() != 1 {
        return Err("hover requires <target>".to_string());
    }
    Ok(BatchStep::Hover(HoverOpts {
        target: args[0].clone(),
        snap: false,
        strict_settle: false,
        timeout_ms: None,
    }))
}

fn parse_scroll(args: &[String]) -> Result<BatchStep, String> {
    let mut direction = ScrollDirection::Down;
    let mut pixels = 480i32;
    let mut to_target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                let d = args.get(i).ok_or("--dir requires value")?;
                direction = match d.as_str() {
                    "down" => ScrollDirection::Down,
                    "up" => ScrollDirection::Up,
                    "left" => ScrollDirection::Left,
                    "right" => ScrollDirection::Right,
                    other => return Err(format!("invalid scroll direction: {other}")),
                };
            }
            "--px" => {
                i += 1;
                let p = args.get(i).ok_or("--px requires integer")?;
                pixels = p.parse().map_err(|_| format!("invalid --px '{p}'"))?;
            }
            "--to" => {
                i += 1;
                to_target = Some(args.get(i).ok_or("--to requires target")?.clone());
            }
            other => return Err(format!("unknown scroll argument: {other}")),
        }
        i += 1;
    }
    Ok(BatchStep::Scroll(ScrollOpts {
        direction,
        pixels,
        to_target,
        snap: false,
        timeout_ms: None,
    }))
}

/// Parses a bare wait duration: `600` or `600ms` (milliseconds).
pub fn parse_wait_duration_ms(arg: &str) -> Option<u64> {
    let digits = arg.strip_suffix("ms").unwrap_or(arg);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn parse_wait(args: &[String]) -> Result<BatchStep, String> {
    let mut text: Option<String> = None;
    let mut url: Option<String> = None;
    let mut selector: Option<String> = None;
    let mut ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--text" => {
                i += 1;
                text = Some(args.get(i).ok_or("--text requires string")?.clone());
            }
            "--url" => {
                i += 1;
                url = Some(args.get(i).ok_or("--url requires glob")?.clone());
            }
            "--selector" => {
                i += 1;
                selector = Some(args.get(i).ok_or("--selector requires target")?.clone());
            }
            "--ms" => {
                i += 1;
                let v = args.get(i).ok_or("--ms requires duration")?;
                ms = Some(v.parse().map_err(|_| format!("invalid --ms '{v}'"))?);
            }
            other => match parse_wait_duration_ms(other) {
                // Shorthand: `wait 600` / `wait 600ms` == `wait --ms 600`.
                Some(v) if ms.is_none() => ms = Some(v),
                _ => return Err(format!("unknown wait flag: {other}")),
            },
        }
        i += 1;
    }
    if text.is_none() && url.is_none() && selector.is_none() && ms.is_none() {
        return Err(
            "wait requires at least one of --text, --url, --selector, --ms (or a bare duration like `wait 600`)"
                .to_string(),
        );
    }
    Ok(BatchStep::Wait(WaitOpts {
        text,
        url,
        selector,
        ms,
        timeout_ms: None,
    }))
}

fn parse_auth(args: &[String]) -> Result<BatchStep, String> {
    if args.len() == 2 && args[0] == "use" {
        Ok(BatchStep::AuthUse {
            name: args[1].clone(),
        })
    } else {
        Err("batch auth only supports 'auth use <profile>'".to_string())
    }
}

fn parse_eval_raw(raw_rest: &str) -> Result<BatchStep, String> {
    let trimmed = raw_rest.trim();
    if trimmed.is_empty() {
        return Err("eval requires <js_expression>".to_string());
    }
    Ok(BatchStep::Eval(EvalOpts {
        timeout_ms: None,
        expression: unquote_outer_eval(trimmed),
    }))
}

fn unquote_outer_eval(expr: &str) -> String {
    let bytes = expr.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == b'\'' || bytes[0] == b'"') {
        let quote = bytes[0];
        let mut out = String::with_capacity(expr.len() - 2);
        let mut chars = expr[1..].char_indices();
        while let Some((idx, c)) = chars.next() {
            if c as u32 == quote as u32 {
                // Only strip outer wrapper if this closing quote is the final character.
                if 1 + idx + c.len_utf8() == expr.len() {
                    return out;
                }
                return expr.to_string();
            }
            if c == '\\' && quote == b'"' {
                if let Some((_, next)) = chars.next() {
                    if matches!(next, '"' | '\\') {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                    continue;
                }
            }
            out.push(c);
        }
    }
    expr.to_string()
}

fn split_batch_tokens(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            match c {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur.push(chars.next().unwrap());
                        } else {
                            cur.push('\\');
                        }
                    } else {
                        return Err("invalid shell quoting: trailing backslash".to_string());
                    }
                }
                _ => cur.push(c),
            }
            continue;
        }
        match c {
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;
                let next = chars
                    .next()
                    .ok_or_else(|| "invalid shell quoting: trailing backslash".to_string())?;
                cur.push(next);
            }
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }

    if in_single || in_double {
        return Err("invalid shell quoting: unterminated quote".to_string());
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_batch_steps() {
        let s1 = parse_batch_step(r#"open http://localhost:3000/login --as admin"#).unwrap();
        assert!(matches!(
            s1,
            BatchStep::Open(OpenOpts {
                wait_until: None,
                url,
                as_profile: Some(p),
                ..
            }) if url == "http://localhost:3000/login" && p == "admin"
        ));

        let s2 = parse_batch_step(r#"fill @1 "dev@playright.dev""#).unwrap();
        assert!(matches!(
            s2,
            BatchStep::Fill(FillOpts {
                target,
                value,
                clear: true,
                ..
            }) if target == "@1" && value == "dev@playright.dev"
        ));

        let s3 = parse_batch_step(r#"wait --url "**/dashboard""#).unwrap();
        assert!(matches!(
            s3,
            BatchStep::Wait(WaitOpts {
                url: Some(u),
                ..
            }) if u == "**/dashboard"
        ));

        let s4 = parse_batch_step("click @3 --dbl --force").unwrap();
        assert!(matches!(
            s4,
            BatchStep::Click(ClickOpts {
                target,
                click_count: 2,
                force: true,
                ..
            }) if target == "@3"
        ));
        let s5 = parse_batch_step(r#"fill #code "SAVE20""#).unwrap();
        assert!(matches!(
            s5,
            BatchStep::Fill(FillOpts {
                target,
                value,
                ..
            }) if target == "#code" && value == "SAVE20"
        ));

        let s6 = parse_batch_step(r##"eval document.querySelector("#id").textContent"##).unwrap();
        assert!(matches!(
            s6,
            BatchStep::Eval(EvalOpts { expression, .. })
                if expression == r##"document.querySelector("#id").textContent"##
        ));

        let s7 = parse_batch_step(r##"eval 'document.querySelector("#id").textContent'"##).unwrap();
        assert!(matches!(
            s7,
            BatchStep::Eval(EvalOpts { expression, .. })
                if expression == r##"document.querySelector("#id").textContent"##
        ));

        let s8 = parse_batch_step(r#"eval "a" + "b""#).unwrap();
        assert!(matches!(
            s8,
            BatchStep::Eval(EvalOpts { expression, .. }) if expression == r#""a" + "b""#
        ));

        let s9 = parse_batch_step("fill @1 --css-var").unwrap();
        assert!(matches!(
            s9,
            BatchStep::Fill(FillOpts { target, value, .. }) if target == "@1" && value == "--css-var"
        ));

        let s10 = parse_batch_step("type @1 -- --delay").unwrap();
        assert!(matches!(
            s10,
            BatchStep::Type(TypeOpts { target, text, .. }) if target == "@1" && text == "--delay"
        ));

        let s11 = parse_batch_step("select @1 -- --opt").unwrap();
        assert!(matches!(
            s11,
            BatchStep::Select(SelectOpts { target, value, .. }) if target == "@1" && value == "--opt"
        ));
    }
}
