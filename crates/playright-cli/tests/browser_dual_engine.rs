//! Grouped dual-engine (Chromium + macOS WebKit) browser parity integration tests.

mod common;

#[path = "browser_dual_engine/console_message_args_and_location.rs"]
mod console_message_args_and_location;
#[path = "browser_dual_engine/context_emulation.rs"]
mod context_emulation;
#[path = "browser_dual_engine/context_events_and_handlers.rs"]
mod context_events_and_handlers;
#[path = "browser_dual_engine/css_visible_pseudo.rs"]
mod css_visible_pseudo;
#[path = "browser_dual_engine/expect_js_prop_a11y.rs"]
mod expect_js_prop_a11y;
#[path = "browser_dual_engine/expose_function.rs"]
mod expose_function;
#[path = "browser_dual_engine/filechooser_and_page_apis.rs"]
mod filechooser_and_page_apis;
#[path = "browser_dual_engine/frames_and_lifecycle.rs"]
mod frames_and_lifecycle;
#[path = "browser_dual_engine/handles_and_selectors.rs"]
mod handles_and_selectors;
#[path = "browser_dual_engine/har_routing_and_recording.rs"]
mod har_routing_and_recording;
#[path = "browser_dual_engine/locator_ops.rs"]
mod locator_ops;
#[path = "browser_dual_engine/locator_text_html.rs"]
mod locator_text_html;
#[path = "browser_dual_engine/p0_timeouts_and_clock.rs"]
mod p0_timeouts_and_clock;
#[path = "browser_dual_engine/page_set_content.rs"]
mod page_set_content;
#[path = "browser_dual_engine/page_tags_and_timeouts.rs"]
mod page_tags_and_timeouts;
#[path = "browser_dual_engine/page_wait_for_function.rs"]
mod page_wait_for_function;
#[path = "browser_dual_engine/route_websocket.rs"]
mod route_websocket;
#[path = "browser_dual_engine/script_navigation.rs"]
mod script_navigation;
#[path = "browser_dual_engine/storage_state_indexeddb.rs"]
mod storage_state_indexeddb;
#[path = "browser_dual_engine/v035_assertions.rs"]
mod v035_assertions;
#[path = "browser_dual_engine/v035_engine.rs"]
mod v035_engine;
#[path = "browser_dual_engine/v036_perf.rs"]
mod v036_perf;
#[path = "browser_dual_engine/video_recording.rs"]
mod video_recording;
#[path = "browser_dual_engine/wave2_options.rs"]
mod wave2_options;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "browser_dual_engine/webkit_linux_smoke.rs"]
mod webkit_linux_smoke;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "browser_dual_engine/webkit_native_network.rs"]
mod webkit_native_network;
