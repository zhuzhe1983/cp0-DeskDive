//! Recognizes exact local commands and hands their updates to the control gate.
use url::Url;

use super::{Action, ControlError, NormPoint, ResultMsg, Target, Update, native, work};
use crate::desktop::{Primitive, Receipt, WindowInfo};
use tokio::time::Instant;

/// Only called by the owner after normal submission and any required review.
/// These targets are already known. Neither grounding nor model verification is needed.
pub(super) async fn execute(
    work: &mut work::Work,
    update: Update,
) -> Result<ResultMsg, ControlError> {
    let receipt = match update {
        Update::Ready(Action::Scroll {
            target: Target::Point(target),
            delta,
        }) => {
            let before = work.before().await?;
            work.apply(before.observation_id, Primitive::Scroll { target, delta })
                .await?
        }
        Update::Ready(Action::Key { chord }) => {
            let before = work.capture(work.capture_request.clone()).await?;
            if !is_browser(before.active_window.as_ref()) {
                return Ok(ResultMsg::Failed(
                    "Focused window is no longer a browser".into(),
                ));
            }
            work.apply(before.observation_id, Primitive::Key { chord })
                .await?
        }
        Update::SemanticAction { intent, target, .. } if intent == "open_url" => {
            let before = work.before().await?;
            let started_at = Instant::now();
            work.wait(native::launch(&intent, &target)).await?;
            Receipt {
                observation_id: before.observation_id,
                started_at,
                completed_at: Instant::now(),
            }
        }
        #[cfg(target_os = "linux")]
        Update::SemanticAction { intent, target, .. } if intent.starts_with("cp0_") => {
            let started_at = Instant::now();
            work.wait(crate::desktop::cp0::execute_cp0_semantic(
                &intent,
                &target,
                work.ctx.cancellation_token.clone(),
            ))
            .await?;
            Receipt {
                observation_id: work
                    .last
                    .as_ref()
                    .map(|o| o.observation_id)
                    .unwrap_or_default(),
                started_at,
                completed_at: Instant::now(),
            }
        }
        _ => {
            return Err(ControlError::InvalidRequest(
                "Unsupported local command".into(),
            ));
        }
    };
    Ok(work::executed(receipt, None))
}

pub(super) fn parse(text: &str) -> Option<Update> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 80 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if [" and ", " then ", "然后", "接着", "并且", ";", "，", ","]
        .iter()
        .any(|connector| lower.contains(connector))
    {
        return None;
    }
    if lower.starts_with("open ") {
        return open_url(text["open ".len()..].trim());
    }

    let phrase = lower.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    let phrase = phrase.trim_end_matches(['.', '!', '?', '。', '！', '？']);
    #[cfg(target_os = "linux")]
    if crate::desktop::cp0::is_cardputerzero()
        && let Some(cp0_update) = parse_cp0(phrase)
    {
        return Some(cp0_update);
    }
    let action = match phrase {
        "clear" | "clear screen" | "clear annotations" | "clear overlay" | "清除标注"
        | "清空标注" => Action::Clear,
        _ => Action::Scroll {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            delta: scroll_delta(phrase)?,
        },
    };
    Some(Update::Ready(action))
}

fn parse_small_count(raw: &str) -> Option<u32> {
    let s = raw
        .trim()
        .trim_end_matches(['个', '個', '下', '次', '步', '格', '页', '頁'])
        .trim();
    if s.is_empty() {
        return Some(1);
    }
    if let Ok(n) = s.parse::<u32>() {
        return (1..=10).contains(&n).then_some(n);
    }
    match s {
        "一" => Some(1),
        "二" | "两" | "兩" => Some(2),
        "三" => Some(3),
        "四" => Some(4),
        "五" => Some(5),
        "六" => Some(6),
        "七" => Some(7),
        "八" => Some(8),
        "九" => Some(9),
        "十" => Some(10),
        _ => None,
    }
}

fn cp0_semantic(intent: &str, target: impl Into<String>, effect: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: effect.into(),
    }
}

/// Parse CardputerZero-specific instant voice commands (Z/C app list navigation,
/// sequential Tab then Enter screen unlock, Tab lock, Enter open, Esc back/home,
/// 4..8 bottom menu keys). Handles both Simplified and Traditional Chinese plus English.
#[allow(dead_code)]
pub(super) fn parse_cp0(phrase: &str) -> Option<Update> {
    let phrase = phrase.trim().trim_end_matches(['.', '!', '?', '。', '！', '？']);
    if phrase.is_empty() {
        return None;
    }
    match phrase {
        // Tab + Enter unlock screen
        "解锁" | "解锁屏幕" | "解屏" | "开锁" | "帮我解锁" | "帮我解锁屏幕" | "把屏幕解锁"
        | "屏幕解锁" | "解鎖" | "解鎖螢幕" | "解鎖屏幕" | "開鎖" | "幫我解鎖" | "幫我解鎖螢幕"
        | "unlock" | "unlock screen" => {
            return Some(cp0_semantic(
                "cp0_unlock",
                "",
                "Unlock CardputerZero screen with Tab then Enter",
            ));
        }
        // Hold Tab 3s lock screen
        "锁屏" | "锁定屏幕" | "锁住屏幕" | "帮我锁屏" | "鎖屏" | "鎖定螢幕" | "鎖定屏幕"
        | "鎖住螢幕" | "幫我鎖屏" | "lock" | "lock screen" => {
            return Some(cp0_semantic(
                "cp0_lock",
                "",
                "Lock CardputerZero screen by holding Tab",
            ));
        }
        // Enter open / confirm selected app
        "打开它" | "打开这个" | "打开这个应用" | "打开当前应用" | "进入" | "确认" | "确定"
        | "回车" | "打開它" | "打開這個" | "打開這個應用" | "打開當前應用" | "進入" | "確認"
        | "確定" | "回車" | "open app" | "press enter" => {
            return Some(cp0_semantic(
                "cp0_enter",
                "",
                "Open highlighted CardputerZero app with Enter",
            ));
        }
        // Esc back
        "返回" | "返回上一级" | "返回上一頁" | "退出" | "退出应用" | "退出應用" => {
            return Some(cp0_semantic(
                "cp0_back",
                "",
                "Go back on CardputerZero mini screen with Esc",
            ));
        }
        // Hold Esc 3s return to APPLaunch app menu list
        "返回主页" | "回主页" | "回到主页" | "回到主界面" | "回桌面" | "返回主頁" | "回主頁"
        | "回到主頁" | "返回菜单列表" | "回到菜单列表" | "返回应用列表" | "回到应用列表"
        | "回应用列表" | "返回菜单" | "长按esc" | "长按返回" | "返回菜單列表" | "回到菜單列表"
        | "返回應用列表" | "回到應用列表" | "回應用列表" | "返回菜單" | "長按esc"
        | "go home" | "app menu" | "menu list" => {
            return Some(cp0_semantic(
                "cp0_home",
                "",
                "Hold Esc for 3s to return to CardputerZero APPLaunch app menu list",
            ));
        }
        // Bottom softkey menu bar shortcuts: keys 4, 5, 6, 7, 8 (slots 1..5 left to right)
        "按4" | "按键4" | "按鍵4" | "菜单1" | "菜單1" | "第一个菜单" | "第一個菜單"
        | "底部第一个" | "底部第一個" | "menu 1" | "softkey 1" => {
            return Some(cp0_semantic("cp0_menu", "4", "Press CardputerZero bottom menu key 4"));
        }
        "按5" | "按键5" | "按鍵5" | "菜单2" | "菜單2" | "第二个菜单" | "第二個菜單"
        | "底部第二个" | "底部第二個" | "menu 2" | "softkey 2" => {
            return Some(cp0_semantic("cp0_menu", "5", "Press CardputerZero bottom menu key 5"));
        }
        "按6" | "按键6" | "按鍵6" | "菜单3" | "菜單3" | "第三个菜单" | "第三個菜單"
        | "底部第三个" | "底部第三個" | "menu 3" | "softkey 3" => {
            return Some(cp0_semantic("cp0_menu", "6", "Press CardputerZero bottom menu key 6"));
        }
        "按7" | "按键7" | "按鍵7" | "菜单4" | "菜單4" | "第四个菜单" | "第四個菜單"
        | "底部第四个" | "底部第四個" | "menu 4" | "softkey 4" => {
            return Some(cp0_semantic("cp0_menu", "7", "Press CardputerZero bottom menu key 7"));
        }
        "按8" | "按键8" | "按鍵8" | "菜单5" | "菜單5" | "第五个菜单" | "第五個菜單"
        | "底部第五个" | "底部第五個" | "menu 5" | "softkey 5" => {
            return Some(cp0_semantic("cp0_menu", "8", "Press CardputerZero bottom menu key 8"));
        }
        _ => {}
    }

    // Z: browse app list left (supports optional step count like "左翻两个", "往左翻3次", "app left 2")
    const LEFT_PREFIXES: &[&str] = &[
        "向左翻应用",
        "往左翻应用",
        "向左翻應用",
        "往左翻應用",
        "左翻应用",
        "左翻應用",
        "向左翻",
        "往左翻",
        "向左移",
        "往左移",
        "左翻",
        "左移",
        "翻左边",
        "翻左邊",
        "向左",
        "往左",
        "上一个应用",
        "上一個應用",
        "上一个",
        "上一個",
        "app left",
        "prev app",
        "previous app",
        "swipe left",
        "go left",
        "left",
    ];
    for prefix in LEFT_PREFIXES {
        if let Some(rest) = phrase.strip_prefix(prefix) {
            if let Some(steps) = parse_small_count(rest) {
                return Some(cp0_semantic(
                    "cp0_app_left",
                    steps.to_string(),
                    "Browse CardputerZero app list left with Z",
                ));
            }
        }
    }

    // C: browse app list right (supports optional step count like "右翻三个", "往右翻2下", "app right 3")
    const RIGHT_PREFIXES: &[&str] = &[
        "向右翻应用",
        "往右翻应用",
        "向右翻應用",
        "往右翻應用",
        "右翻应用",
        "右翻應用",
        "向右翻",
        "往右翻",
        "向右移",
        "往右移",
        "右翻",
        "右移",
        "翻右边",
        "翻右邊",
        "向右",
        "往右",
        "下一个应用",
        "下一個應用",
        "下一个",
        "下一個",
        "app right",
        "next app",
        "swipe right",
        "go right",
        "right",
    ];
    for prefix in RIGHT_PREFIXES {
        if let Some(rest) = phrase.strip_prefix(prefix) {
            if let Some(steps) = parse_small_count(rest) {
                return Some(cp0_semantic(
                    "cp0_app_right",
                    steps.to_string(),
                    "Browse CardputerZero app list right with C",
                ));
            }
        }
    }

    None
}

pub(super) fn parse_browser(text: &str, active_window: Option<&WindowInfo>) -> Option<Update> {
    if text.trim().chars().count() > 80 || !is_browser(active_window) {
        return None;
    }
    let phrase = text
        .to_ascii_lowercase()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mac = cfg!(target_os = "macos");
    let modifier = if mac { "Cmd" } else { "Ctrl" };
    let keys: &[&str] = match phrase.trim_end_matches(['.', '!', '。', '！']) {
        "next tab" | "下一个标签页" => &["Ctrl", "Tab"],
        "previous tab" | "prev tab" | "上一个标签页" => &["Ctrl", "Shift", "Tab"],
        "select all" | "全选" => &[modifier, "a"],
        "reload" | "refresh" | "刷新" | "刷新页面" | "重新加载" => &[modifier, "r"],
        "back" | "go back" | "后退" | "返回上一页" => {
            if mac {
                &["Cmd", "["]
            } else {
                &["Alt", "Left"]
            }
        }
        "forward" | "go forward" | "前进" => {
            if mac {
                &["Cmd", "]"]
            } else {
                &["Alt", "Right"]
            }
        }
        "find" | "查找" | "页内查找" => &[modifier, "f"],
        _ => return None,
    };
    let chord = keys.iter().map(|key| (*key).to_owned()).collect();
    Some(Update::Ready(Action::Key { chord }))
}

fn open_url(target: &str) -> Option<Update> {
    if target.starts_with('-') || target.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = Url::parse(target).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then(|| Update::SemanticAction {
        intent: "open_url".into(),
        target: target.into(),
        expected_effect: "Open URL".into(),
    })
}

fn scroll_delta(phrase: &str) -> Option<i32> {
    // The desktop backends use positive for up (X11 button 4) and negative
    // for down (X11 button 5).
    match phrase {
        "scroll up" | "向上滚" => Some(3),
        "scroll down" | "向下滚" => Some(-3),
        "page up" => Some(8),
        "page down" => Some(-8),
        _ => {
            let (direction, count) = phrase.strip_prefix("scroll ")?.split_once(' ')?;
            let sign = match direction {
                "up" => 1,
                "down" => -1,
                _ => return None,
            };
            if !count.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let steps = count.bytes().fold(0, |steps, digit| {
                (steps * 10 + i32::from(digit - b'0')).min(20)
            });
            (steps > 0).then_some(sign * steps)
        }
    }
}

fn is_browser(window: Option<&WindowInfo>) -> bool {
    const NAMES: &[&str] = &[
        "firefox", "chrome", "chromium", "brave", "safari", "vivaldi", "opera",
    ];
    const TITLE_EXACT: &[&str] = &[
        "firefox",
        "mozilla firefox",
        "google chrome",
        "chromium",
        "brave",
        "safari",
        "vivaldi",
        "opera",
        "microsoft edge",
    ];
    const TITLE_BROWSERS: &[&str] = &[
        "google chrome",
        "chrome",
        "chromium",
        "mozilla firefox",
        "firefox",
        "brave",
        "microsoft edge",
        "edge",
        "vivaldi",
        "opera",
        "safari",
    ];
    let Some(window) = window else { return false };
    let boundary = |c: char| !c.is_alphanumeric();
    let app = window
        .app
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    // Windows reports window classes here. Electron shares Chromium's classes.
    let generic = app.starts_with("chrome_widgetwin_")
        || matches!(
            app.as_str(),
            "chrome_renderwidgethosthwnd" | "mozillawindowclass"
        );
    if !app.is_empty() && !generic {
        // Hyphenated app IDs such as google-chrome and microsoft-edge split into tokens.
        return app
            .split(boundary)
            .any(|token| NAMES.contains(&token) || matches!(token, "msedge" | "edge" | "arc"));
    }
    let title = window.title.trim().to_ascii_lowercase();
    TITLE_EXACT.contains(&title.as_str())
        || TITLE_BROWSERS.iter().any(|browser| {
            title.ends_with(&format!(" - {browser}"))
                || title.ends_with(&format!(" — {browser}"))
                || title.ends_with(&format!(" | {browser}"))
                || title.ends_with(&format!(" ({browser})"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_clear_and_scroll_phrases_follow_the_desktop_scroll_sign() {
        for text in [
            "clear",
            "  CLEAR\t SCREEN!  ",
            "clear annotations.",
            "clear overlay",
            "清除标注。",
            "清空标注！",
        ] {
            assert_eq!(parse(text), Some(Update::Ready(Action::Clear)), "{text}");
        }
        for (text, delta) in [
            ("scroll up", 3),
            ("向上滚", 3),
            ("scroll up 5", 5),
            ("scroll up 100000000000000000000", 20),
            ("page up", 8),
            ("scroll down", -3),
            ("向下滚", -3),
            ("scroll down 25", -20),
            ("page down", -8),
        ] {
            assert_eq!(
                parse(text),
                Some(Update::Ready(Action::Scroll {
                    target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                    delta,
                })),
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_composite_and_unrecognized_commands() {
        for text in [
            "",
            "   ",
            "clear screen AND scroll up",
            "clear THEN next tab",
            "清除标注然后向上滚",
            "清除标注接着向上滚",
            "清除标注并且向上滚",
            "clear;scroll down",
            "clear,scroll down",
            "清除标注，向上滚",
            "scroll down 0",
            "scroll up -5",
            "scroll down 3 pages",
            "click here",
            "type hello",
            "again",
            "open terminal",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        let long = format!("open https://example.com/{}", "界".repeat(60));
        assert_eq!(parse(&long), None);
    }

    #[test]
    fn tab_switching_requires_a_browser_name_or_token() {
        let window = |app: &str, title: &str| WindowInfo {
            id: String::new(),
            title: title.into(),
            app: Some(app.into()),
            bounds: None,
        };
        let firefox = window("FireFox", "Inbox");
        let chrome = window("org.chromium.Chromium", "Draft");
        let safari = window("", "Inbox (Safari)");
        let editor = window("Editor", "Knowledge");
        let next = Some(Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "Tab".into()],
        }));
        let previous = Some(Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "Shift".into(), "Tab".into()],
        }));
        for app in [
            "Chrome_WidgetWin_1",
            "chrome_widgetwin_0",
            "Chrome_WidgetWin_2",
            "Chrome_RenderWidgetHostHWND",
        ] {
            assert_eq!(
                parse_browser(
                    "next tab",
                    Some(&window(app, "main.rs — Visual Studio Code"))
                ),
                None
            );
            for title in ["Inbox — Google Chrome", "Inbox — Microsoft Edge"] {
                assert_eq!(parse_browser("next tab", Some(&window(app, title))), next);
            }
        }
        assert_eq!(
            parse_browser(
                "next tab",
                Some(&window("MozillaWindowClass", "Docs — Mozilla Firefox"))
            ),
            next
        );
        assert_eq!(
            parse_browser("next tab", Some(&window("MozillaWindowClass", "Notes"))),
            None
        );
        assert_eq!(parse_browser("next tab", Some(&firefox)), next);
        assert_eq!(parse_browser("下一个标签页", Some(&chrome)), next);
        for text in ["previous tab", "prev tab", "上一个标签页"] {
            assert_eq!(parse_browser(text, Some(&safari)), previous);
        }
        assert_eq!(parse_browser("next tab", Some(&editor)), None);
        assert_eq!(parse_browser("next tab", None), None);
        assert_eq!(parse("next tab"), None);
        for w in [
            window("Editor", "Google Chrome"),
            window("", "Edge Case Handling — VS Code"),
            window("", "Arc"),
            window("", "Microsoft Edgeware"),
            window("", "firefox-notes.md"),
        ] {
            assert_eq!(parse_browser("next tab", Some(&w)), None);
        }
        assert_eq!(
            parse_browser("NEXT TAB!", Some(&window("", "Inbox — Microsoft Edge"))),
            next
        );
    }

    #[test]
    fn opens_only_a_single_http_url_and_preserves_its_spelling() {
        for target in ["https://example.com/Mixed?q=2", "http://localhost:8080"] {
            assert_eq!(
                parse(&format!("  OpEn  {target}  ")),
                Some(Update::SemanticAction {
                    intent: "open_url".into(),
                    target: target.into(),
                    expected_effect: "Open URL".into(),
                })
            );
        }
        for text in [
            "open ",
            "open example.com",
            "open https://",
            "open -https://example.com",
            "open ftp://example.com/",
            "open file:///tmp/example",
            "open https://example.com/ next please",
            "open https://exam\tple.com",
            "open https://example.com/\0abc",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn browser_shortcuts_are_exact_and_require_browser_focus() {
        let mut window = WindowInfo {
            id: String::new(),
            title: "Inbox".into(),
            app: Some("Firefox".into()),
            bounds: None,
        };
        for text in [
            "select all and press delete",
            "find foo",
            "全选然后删除",
            "刷新并提交",
        ] {
            assert_eq!(parse_browser(text, Some(&window)), None, "{text}");
        }
        assert_eq!(
            parse_browser("  SELECT   ALL！ ", Some(&window)),
            parse_browser("全选", Some(&window))
        );
        window.app = Some("Editor".into());
        for text in ["select all", "刷新", "back", "forward", "查找"] {
            assert_eq!(parse_browser(text, Some(&window)), None);
            assert_eq!(parse_browser(text, None), None);
        }
    }

    #[test]
    fn cardputerzero_instant_phrases_cover_zc_app_nav_and_tab_enter_unlock() {
        assert_eq!(
            parse_cp0("左翻"),
            Some(cp0_semantic(
                "cp0_app_left",
                "1",
                "Browse CardputerZero app list left with Z",
            ))
        );
        assert_eq!(
            parse_cp0("往左翻两个"),
            Some(cp0_semantic(
                "cp0_app_left",
                "2",
                "Browse CardputerZero app list left with Z",
            ))
        );
        assert_eq!(
            parse_cp0("右翻3次！"),
            Some(cp0_semantic(
                "cp0_app_right",
                "3",
                "Browse CardputerZero app list right with C",
            ))
        );
        assert_eq!(
            parse_cp0("下一個應用"),
            Some(cp0_semantic(
                "cp0_app_right",
                "1",
                "Browse CardputerZero app list right with C",
            ))
        );
        for unlock in ["解锁", "解锁屏幕。", "解鎖螢幕", "unlock screen"] {
            assert_eq!(
                parse_cp0(unlock),
                Some(cp0_semantic(
                    "cp0_unlock",
                    "",
                    "Unlock CardputerZero screen with Tab then Enter",
                )),
                "{unlock}"
            );
        }
        assert_eq!(
            parse_cp0("锁屏"),
            Some(cp0_semantic(
                "cp0_lock",
                "",
                "Lock CardputerZero screen by holding Tab",
            ))
        );
        assert_eq!(
            parse_cp0("打开它"),
            Some(cp0_semantic(
                "cp0_enter",
                "",
                "Open highlighted CardputerZero app with Enter",
            ))
        );
        assert_eq!(
            parse_cp0("返回"),
            Some(cp0_semantic(
                "cp0_back",
                "",
                "Go back on CardputerZero mini screen with Esc",
            ))
        );
        for home in ["返回主页", "返回菜单列表", "返回应用列表", "長按esc"] {
            assert_eq!(
                parse_cp0(home),
                Some(cp0_semantic(
                    "cp0_home",
                    "",
                    "Hold Esc for 3s to return to CardputerZero APPLaunch app menu list",
                )),
                "{home}"
            );
        }
        for (phrase, key) in [
            ("按4", "4"),
            ("底部第一个", "4"),
            ("菜单2", "5"),
            ("按6", "6"),
            ("第四个菜单", "7"),
            ("按8", "8"),
        ] {
            assert_eq!(
                parse_cp0(phrase),
                Some(cp0_semantic(
                    "cp0_menu",
                    key,
                    &format!("Press CardputerZero bottom menu key {key}"),
                )),
                "{phrase}"
            );
        }
    }
}
