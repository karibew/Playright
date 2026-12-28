//! Grouped Chromium / single-engine browser feature and phase acceptance integration tests.

mod common;

#[path = "browser_chromium/locator_wait_and_states.rs"]
mod locator_wait_and_states;
#[path = "browser_chromium/page_pdf.rs"]
mod page_pdf;
#[path = "browser_chromium/phase4_acceptance.rs"]
mod phase4_acceptance;
#[path = "browser_chromium/phase5_acceptance.rs"]
mod phase5_acceptance;
#[path = "browser_chromium/phase6_acceptance.rs"]
mod phase6_acceptance;
#[path = "browser_chromium/screenshot_options.rs"]
mod screenshot_options;
#[path = "browser_chromium/v034_parity_regressions.rs"]
mod v034_parity_regressions;
#[path = "browser_chromium/v036_cdp_session.rs"]
mod v036_cdp_session;
#[cfg(not(target_os = "macos"))]
#[path = "browser_chromium/v037_keyboard.rs"]
mod v037_keyboard;
