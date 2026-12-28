use super::*;

pub(super) fn chain_has_enter_frame(chain: &LocatorChain) -> bool {
    chain.steps.iter().any(|step| match step {
        LocatorStep::EnterFrame => true,
        LocatorStep::Filter { has, has_not, .. } => {
            has.as_deref().is_some_and(chain_has_enter_frame)
                || has_not.as_deref().is_some_and(chain_has_enter_frame)
        }
        LocatorStep::And { other } | LocatorStep::Or { other } => chain_has_enter_frame(other),
        _ => false,
    })
}

#[cfg(target_os = "macos")]
pub(super) fn mac_editing_commands(modifiers: u32, code: &str) -> &'static [&'static str] {
    // CDP modifier bits: Alt = 1, Control = 2, Meta = 4, Shift = 8.
    const ALT: u32 = 1;
    const CTRL: u32 = 2;
    const META: u32 = 4;
    const SHIFT: u32 = 8;

    let normalized_buf;
    let norm_code = if code.len() == 1 {
        let ch = code.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            normalized_buf = format!("Key{}", (ch as char).to_ascii_uppercase());
            normalized_buf.as_str()
        } else {
            code
        }
    } else {
        code
    };

    match (modifiers, norm_code) {
        (0, "Backspace") => &["deleteBackward"],
        (0, "Delete") => &["deleteForward"],
        (0, "ArrowLeft") => &["moveLeft"],
        (SHIFT, "ArrowLeft") => &["moveLeftAndModifySelection"],
        (0, "ArrowRight") => &["moveRight"],
        (SHIFT, "ArrowRight") => &["moveRightAndModifySelection"],
        (0, "ArrowUp") => &["moveUp"],
        (SHIFT, "ArrowUp") => &["moveUpAndModifySelection"],
        (0, "ArrowDown") => &["moveDown"],
        (SHIFT, "ArrowDown") => &["moveDownAndModifySelection"],
        (META, "ArrowLeft") => &["moveToLeftEndOfLine"],
        (m, "ArrowLeft") if m == META | SHIFT => &["moveToLeftEndOfLineAndModifySelection"],
        (META, "ArrowRight") => &["moveToRightEndOfLine"],
        (m, "ArrowRight") if m == META | SHIFT => &["moveToRightEndOfLineAndModifySelection"],
        (META, "ArrowUp") => &["moveToBeginningOfDocument"],
        (m, "ArrowUp") if m == META | SHIFT => &["moveToBeginningOfDocumentAndModifySelection"],
        (META, "ArrowDown") => &["moveToEndOfDocument"],
        (m, "ArrowDown") if m == META | SHIFT => &["moveToEndOfDocumentAndModifySelection"],
        (META, "Backspace") => &["deleteToBeginningOfLine"],
        (ALT, "ArrowLeft") => &["moveWordLeft"],
        (m, "ArrowLeft") if m == ALT | SHIFT => &["moveWordLeftAndModifySelection"],
        (ALT, "ArrowRight") => &["moveWordRight"],
        (m, "ArrowRight") if m == ALT | SHIFT => &["moveWordRightAndModifySelection"],
        (ALT, "ArrowUp") => &["moveBackward", "moveToBeginningOfParagraph"],
        (m, "ArrowUp") if m == ALT | SHIFT => &["moveParagraphBackwardAndModifySelection"],
        (ALT, "ArrowDown") => &["moveForward", "moveToEndOfParagraph"],
        (m, "ArrowDown") if m == ALT | SHIFT => &["moveParagraphForwardAndModifySelection"],
        (ALT, "Backspace") => &["deleteWordBackward"],
        (ALT, "Delete") => &["deleteWordForward"],
        (CTRL, "KeyA") => &["moveToBeginningOfParagraph"],
        (m, "KeyA") if m == CTRL | SHIFT => &["moveToBeginningOfParagraphAndModifySelection"],
        (CTRL, "KeyE") => &["moveToEndOfParagraph"],
        (m, "KeyE") if m == CTRL | SHIFT => &["moveToEndOfParagraphAndModifySelection"],
        (CTRL, "KeyB") => &["moveBackward"],
        (m, "KeyB") if m == CTRL | SHIFT => &["moveBackwardAndModifySelection"],
        (CTRL, "KeyF") => &["moveForward"],
        (m, "KeyF") if m == CTRL | SHIFT => &["moveForwardAndModifySelection"],
        (CTRL, "KeyN") => &["moveDown"],
        (m, "KeyN") if m == CTRL | SHIFT => &["moveDownAndModifySelection"],
        (CTRL, "KeyP") => &["moveUp"],
        (m, "KeyP") if m == CTRL | SHIFT => &["moveUpAndModifySelection"],
        (CTRL, "KeyD") => &["deleteForward"],
        (CTRL, "KeyH") => &["deleteBackward"],
        (CTRL, "KeyK") => &["deleteToEndOfParagraph"],
        (CTRL, "KeyT") => &["transpose"],
        (CTRL, "KeyO") => &["insertNewlineIgnoringFieldEditor"],
        (CTRL, "KeyV") => &["pageDown"],
        (CTRL, "KeyY") => &["yank"],
        (META, "KeyA") => &["selectAll"],
        (META, "KeyC") => &["copy"],
        (META, "KeyV") => &["paste"],
        (META, "KeyX") => &["cut"],
        (META, "KeyZ") => &["undo"],
        (m, "KeyZ") if m == META | SHIFT => &["redo"],
        (0, "Home") => &["scrollToBeginningOfDocument"],
        (SHIFT, "Home") => &["moveToBeginningOfDocumentAndModifySelection"],
        (0, "End") => &["scrollToEndOfDocument"],
        (SHIFT, "End") => &["moveToEndOfDocumentAndModifySelection"],
        _ => &[],
    }
}

pub(super) fn modifier_bit_for_token(token: &str) -> u32 {
    playright_engine::modifier_bit_for_token(token)
}

pub(super) fn map_key_descriptor(token: &str) -> (String, String, u32, Option<String>) {
    match token {
        "Shift" | "ShiftLeft" => ("Shift".into(), "ShiftLeft".into(), 16, None),
        "ShiftRight" => ("Shift".into(), "ShiftRight".into(), 16, None),
        "Control" | "ControlLeft" => ("Control".into(), "ControlLeft".into(), 17, None),
        "ControlRight" => ("Control".into(), "ControlRight".into(), 17, None),
        "Alt" | "AltLeft" => ("Alt".into(), "AltLeft".into(), 18, None),
        "AltRight" => ("Alt".into(), "AltRight".into(), 18, None),
        "Meta" | "MetaLeft" => ("Meta".into(), "MetaLeft".into(), 91, None),
        "MetaRight" => ("Meta".into(), "MetaRight".into(), 93, None),
        "ControlOrMeta" => {
            if cfg!(target_os = "macos") {
                ("Meta".into(), "MetaLeft".into(), 91, None)
            } else {
                ("Control".into(), "ControlLeft".into(), 17, None)
            }
        }
        "Enter" => ("Enter".into(), "Enter".into(), 13, Some("\r".into())),
        "Tab" => ("Tab".into(), "Tab".into(), 9, None),
        "Escape" | "Esc" => ("Escape".into(), "Escape".into(), 27, None),
        "Backspace" => ("Backspace".into(), "Backspace".into(), 8, None),
        "Delete" => ("Delete".into(), "Delete".into(), 46, None),
        "Space" | " " => (" ".into(), "Space".into(), 32, Some(" ".into())),
        "ArrowUp" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "ArrowDown" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "ArrowLeft" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "ArrowRight" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        "Home" => ("Home".into(), "Home".into(), 36, None),
        "End" => ("End".into(), "End".into(), 35, None),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, None),
        "PageDown" => ("PageDown".into(), "PageDown".into(), 34, None),
        // Blink opens the keyboard context menu on VK_APPS, or VK_F10 with Shift.
        "ContextMenu" => ("ContextMenu".into(), "ContextMenu".into(), 93, None),
        other => {
            if let Some(vk) = function_key_vk(other) {
                return (other.to_string(), other.to_string(), vk, None);
            }
            if other.chars().count() == 1 {
                let ch = other.chars().next().unwrap();
                let (code, vk) = us_layout_char_code_vk(ch);
                (other.to_string(), code, vk, Some(other.to_string()))
            } else {
                (other.to_string(), other.to_string(), 0, None)
            }
        }
    }
}

/// Maps a single US-layout character to its DOM `KeyboardEvent.code` and Windows Virtual Key code.
/// Unmapped characters return `("", 0)` so callers omit `code`/`windowsVirtualKeyCode` instead of
/// sending colliding ASCII codepoints (e.g. `.` = 46 = `VK_DELETE`) (#197).
pub(super) fn us_layout_char_code_vk(ch: char) -> (String, u32) {
    if ch.is_ascii_alphabetic() {
        let up = ch.to_ascii_uppercase();
        return (format!("Key{up}"), up as u32);
    }
    if ch.is_ascii_digit() {
        return (format!("Digit{ch}"), ch as u32);
    }
    let mapped = match ch {
        '!' => ("Digit1", 49),
        '@' => ("Digit2", 50),
        '#' => ("Digit3", 51),
        '$' => ("Digit4", 52),
        '%' => ("Digit5", 53),
        '^' => ("Digit6", 54),
        '&' => ("Digit7", 55),
        '*' => ("Digit8", 56),
        '(' => ("Digit9", 57),
        ')' => ("Digit0", 48),
        '-' | '_' => ("Minus", 189),
        '=' | '+' => ("Equal", 187),
        '[' | '{' => ("BracketLeft", 219),
        ']' | '}' => ("BracketRight", 221),
        '\\' | '|' => ("Backslash", 220),
        ';' | ':' => ("Semicolon", 186),
        '\'' | '"' => ("Quote", 222),
        '`' | '~' => ("Backquote", 192),
        ',' | '<' => ("Comma", 188),
        '.' | '>' => ("Period", 190),
        '/' | '?' => ("Slash", 191),
        _ => return (String::new(), 0),
    };
    (mapped.0.to_string(), mapped.1)
}

/// The virtual key code of `F1`…`F24` (VK_F1 = 112), as in Playwright's US layout.
pub(super) fn function_key_vk(token: &str) -> Option<u32> {
    let digits = token.strip_prefix('F').filter(|d| !d.starts_with('0'))?;
    match digits.parse::<u32>() {
        Ok(n @ 1..=24) => Some(111 + n),
        _ => None,
    }
}

/// Reads the page's current client hints in the shape `Emulation.setUserAgentOverride` takes.
pub(super) const UA_METADATA_JS: &str = r#"(async () => {
  const d = navigator.userAgentData;
  if (!d || !d.getHighEntropyValues) return null;
  const h = await d.getHighEntropyValues(['architecture', 'bitness', 'model', 'platformVersion', 'fullVersionList', 'wow64']);
  return {
    brands: d.brands || [],
    fullVersionList: h.fullVersionList || [],
    platform: d.platform || '',
    platformVersion: h.platformVersion || '',
    architecture: h.architecture || '',
    model: h.model || '',
    mobile: !!d.mobile,
    bitness: h.bitness || '',
    wow64: !!h.wow64,
  };
})()"#;

pub(super) fn parse_three_part_version(raw: &str) -> Option<String> {
    let mut nums = [0u32; 3];
    let mut count = 0usize;
    for part in raw.trim().split(['.', '_', '-']) {
        if count == 3 {
            break;
        }
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums[count] = digits.parse().ok()?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(format!("{}.{}.{}", nums[0], nums[1], nums[2]))
}

pub(super) fn host_os_version() -> Option<&'static str> {
    static HOST_VER: OnceLock<Option<String>> = OnceLock::new();
    HOST_VER
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            {
                let mut buf = [0u8; 64];
                let mut len = buf.len();
                let rc = unsafe {
                    libc::sysctlbyname(
                        c"kern.osproductversion".as_ptr(),
                        buf.as_mut_ptr().cast(),
                        &mut len,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if rc == 0 && len > 0 {
                    let end = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
                    if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                        if let Some(v) = parse_three_part_version(s) {
                            return Some(v);
                        }
                    }
                }
                None
            }
            #[cfg(target_os = "linux")]
            {
                let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
                if unsafe { libc::uname(&mut uts) } == 0 {
                    let cstr = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) };
                    if let Ok(s) = cstr.to_str() {
                        if let Some(v) = parse_three_part_version(s) {
                            return Some(v);
                        }
                    }
                }
                None
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                None
            }
        })
        .as_deref()
}

pub(super) fn derive_vendor_brand(
    user_agent: &str,
    product_name: &str,
    binary_path: Option<&Path>,
) -> Option<&'static str> {
    let bin_lc = binary_path
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let is_headless_shell =
        bin_lc.contains("headless-shell") || bin_lc.contains("headless_shell");
    if !is_headless_shell
        && (bin_lc.contains("chrome for testing") || bin_lc.contains("chrome-for-testing"))
    {
        Some("Google Chrome for Testing")
    } else if !is_headless_shell
        && (bin_lc.contains("google chrome")
            || bin_lc.contains("google-chrome")
            || bin_lc.contains("google/chrome")
            || bin_lc.contains("google\\chrome"))
    {
        Some("Google Chrome")
    } else if user_agent.contains("Edg/")
        || bin_lc.contains("msedge")
        || bin_lc.contains("microsoft edge")
    {
        Some("Microsoft Edge")
    } else if bin_lc.contains("brave") {
        Some("Brave")
    } else if is_headless_shell
        || (bin_lc.is_empty()
            && (product_name.eq_ignore_ascii_case("HeadlessChrome")
                || user_agent.contains("HeadlessChrome/")))
    {
        Some("HeadlessChrome")
    } else {
        None
    }
}

pub(super) fn derive_platform_version(user_agent: &str, platform: &str, host_ver: Option<&str>) -> String {
    match platform {
        "macOS" => {
            let ua_ver = user_agent
                .split_once("Mac OS X ")
                .and_then(|(_, tail)| {
                    let tok: String = tail
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '_' || *c == '.')
                        .collect();
                    parse_three_part_version(&tok)
                });
            // Chromium's reduced UA string freezes macOS at 10_15_7 while `userAgentData`
            // exposes the real macOS release from the host system.
            match (ua_ver.as_deref(), host_ver) {
                (None | Some("10.15.7"), Some(hv)) if cfg!(target_os = "macos") => hv.to_string(),
                (Some(uv), _) => uv.to_string(),
                (None, _) => String::new(),
            }
        }
        "Windows" => {
            if let Some((_, tail)) = user_agent.split_once("Windows NT ") {
                let tok: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                match tok.as_str() {
                    "6.3" => return "0.3.0".to_string(),
                    "6.2" => return "0.2.0".to_string(),
                    "6.1" => return "0.1.0".to_string(),
                    _ => {
                        if let Some(v) = parse_three_part_version(&tok) {
                            return v;
                        }
                    }
                }
            }
            if cfg!(target_os = "windows") {
                host_ver.unwrap_or("").to_string()
            } else {
                String::new()
            }
        }
        "Android" => user_agent
            .split_once("Android ")
            .and_then(|(_, tail)| parse_three_part_version(tail))
            .unwrap_or_default(),
        "Chrome OS" => user_agent
            .split_once("CrOS ")
            .and_then(|(_, tail)| tail.split_whitespace().nth(1))
            .and_then(parse_three_part_version)
            .unwrap_or_default(),
        "Linux" => {
            if cfg!(target_os = "linux") {
                host_ver.unwrap_or("").to_string()
            } else {
                // A host version only describes the host's own OS.
                String::new()
            }
        }
        _ => String::new(),
    }
}

/// Client hints rebuilt from the user agent string, browser product (`Chrome/158.0.7000.1` or
/// `HeadlessChrome/158.0.7000.1`), launched binary path, and host OS version, for when the page
/// is still on `about:blank` (not a secure context).
pub(super) fn derive_ua_metadata(
    user_agent: &str,
    product: &str,
    binary_path: Option<&Path>,
    host_ver: Option<&str>,
) -> Option<Value> {
    let (prod_name, full) = product.split_once('/').filter(|(_, v)| !v.is_empty())?;
    let major = full.split('.').next().unwrap_or(full);
    let platform = if user_agent.contains("Android") {
        "Android"
    } else if user_agent.contains("Mac OS X") || user_agent.contains("Macintosh") {
        "macOS"
    } else if user_agent.contains("Windows") {
        "Windows"
    } else if user_agent.contains("CrOS") {
        "Chrome OS"
    } else {
        "Linux"
    };
    let mobile = user_agent.contains("Mobile") || (platform == "Android" && user_agent.contains("wv"));
    let architecture = if mobile && platform == "Android" {
        ""
    } else if user_agent.contains("aarch64") || user_agent.contains("arm64") {
        "arm"
    } else if user_agent.contains("x86_64") || user_agent.contains("Win64") || user_agent.contains("WOW64") {
        if platform == "macOS" && cfg!(target_arch = "aarch64") {
            "arm"
        } else {
            "x86"
        }
    } else if cfg!(target_arch = "aarch64") {
        "arm"
    } else {
        "x86"
    };
    let platform_version = derive_platform_version(user_agent, platform, host_ver);
    let vendor_brand = derive_vendor_brand(user_agent, prod_name, binary_path);

    let mut brands = vec![json!({ "brand": "Chromium", "version": major })];
    let mut full_version_list = vec![json!({ "brand": "Chromium", "version": full })];
    if let Some(vendor) = vendor_brand {
        brands.push(json!({ "brand": vendor, "version": major }));
        full_version_list.push(json!({ "brand": vendor, "version": full }));
    }
    brands.push(json!({ "brand": "Not.A/Brand", "version": "24" }));
    full_version_list.push(json!({ "brand": "Not.A/Brand", "version": "24.0.0.0" }));

    Some(json!({
        "brands": brands,
        "fullVersionList": full_version_list,
        "platform": platform,
        "platformVersion": platform_version,
        "architecture": architecture,
        "model": "",
        "mobile": mobile,
        "bitness": if mobile && platform == "Android" { "" } else { "64" },
        "wow64": user_agent.contains("WOW64"),
    }))
}

pub(super) fn ua_override_params(user_agent: &str, locale: &str, metadata: Option<Value>) -> Value {
    let mut params = json!({ "userAgent": user_agent, "acceptLanguage": locale });
    if let Some(meta) = metadata {
        params["userAgentMetadata"] = meta;
    }
    params
}

pub(super) fn parse_pdf_length_inches(raw: &str, name: &str, allow_zero: bool) -> Result<f64, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Failed to parse {name} value: empty string"),
            false,
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let (num_str, divisor) = if let Some(v) = lower.strip_suffix("px") {
        (v.trim(), 96.0)
    } else if let Some(v) = lower.strip_suffix("in") {
        (v.trim(), 1.0)
    } else if let Some(v) = lower.strip_suffix("cm") {
        (v.trim(), 2.54)
    } else if let Some(v) = lower.strip_suffix("mm") {
        (v.trim(), 25.4)
    } else {
        (trimmed, 96.0)
    };
    let val: f64 = num_str.parse().map_err(|_| {
        EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Failed to parse {name} value: {raw}"),
            false,
        )
    })?;
    if !val.is_finite() || val < 0.0 || (!allow_zero && val == 0.0) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Invalid {name} value: {raw}"),
            false,
        ));
    }
    Ok(val / divisor)
}

pub(super) fn paper_format_inches(format: &str) -> Option<(f64, f64)> {
    match format.to_ascii_lowercase().as_str() {
        "letter" => Some((8.5, 11.0)),
        "legal" => Some((8.5, 14.0)),
        "tabloid" => Some((11.0, 17.0)),
        "ledger" => Some((17.0, 11.0)),
        "a0" => Some((33.1, 46.8)),
        "a1" => Some((23.4, 33.1)),
        "a2" => Some((16.54, 23.4)),
        "a3" => Some((11.7, 16.54)),
        "a4" => Some((8.27, 11.7)),
        "a5" => Some((5.83, 8.27)),
        "a6" => Some((4.13, 5.83)),
        _ => None,
    }
}

pub(super) fn build_print_to_pdf_params(opts: &playright_protocol::PdfOpts) -> Result<Value, EngineError> {
    let scale = opts.scale.unwrap_or(1.0);
    if !(0.1..=2.0).contains(&scale) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("scale must be between 0.1 and 2, got {scale}"),
            false,
        ));
    }

    let (paper_width, paper_height) = if let Some(ref fmt) = opts.format {
        paper_format_inches(fmt).ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("Unknown paper format: {fmt}"),
                false,
            )
        })?
    } else {
        let w = match opts.width.as_deref() {
            Some(raw) => parse_pdf_length_inches(raw, "width", false)?,
            None => 8.5,
        };
        let h = match opts.height.as_deref() {
            Some(raw) => parse_pdf_length_inches(raw, "height", false)?,
            None => 11.0,
        };
        (w, h)
    };

    let margin_top = match opts.margin.as_ref().and_then(|m| m.top.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.top", true)?,
        None => 0.0,
    };
    let margin_right = match opts.margin.as_ref().and_then(|m| m.right.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.right", true)?,
        None => 0.0,
    };
    let margin_bottom = match opts.margin.as_ref().and_then(|m| m.bottom.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.bottom", true)?,
        None => 0.0,
    };
    let margin_left = match opts.margin.as_ref().and_then(|m| m.left.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.left", true)?,
        None => 0.0,
    };

    Ok(json!({
        "landscape": opts.landscape.unwrap_or(false),
        "displayHeaderFooter": opts.display_header_footer.unwrap_or(false),
        "printBackground": opts.print_background.unwrap_or(false),
        "scale": scale,
        "paperWidth": paper_width,
        "paperHeight": paper_height,
        "marginTop": margin_top,
        "marginBottom": margin_bottom,
        "marginLeft": margin_left,
        "marginRight": margin_right,
        "pageRanges": opts.page_ranges.as_deref().unwrap_or(""),
        "headerTemplate": opts.header_template.as_deref().unwrap_or(""),
        "footerTemplate": opts.footer_template.as_deref().unwrap_or(""),
        "preferCSSPageSize": opts.prefer_css_page_size.unwrap_or(false),
        "generateDocumentOutline": opts.outline.unwrap_or(false),
        "generateTaggedPDF": opts.tagged.unwrap_or(false),
        "transferMode": "ReturnAsBase64",
    }))
}

