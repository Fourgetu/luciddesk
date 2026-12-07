//! Read-only environment compatibility and conflict preflight for installer and startup.
use std::{collections::BTreeSet, ffi::OsStr, fs, path::Path};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, PROCESSENTRY32W,
        Process32FirstW, Process32NextW, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
    },
    UI::WindowsAndMessaging::{GetShellWindow, GetSystemMetrics, GetWindowThreadProcessId},
};
use windows_version::OsVersion;

pub const MIN_WINDOWS_BUILD: u32 = 17763;
const WIN11_MIN_BUILD: u32 = 22000;
const SM_REMOTESESSION: i32 = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStatus {
    Ok = 0,
    Warning = 1,
    Blocked = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleKind {
    DesktopHook,
    Security,
}

struct MatchRule {
    needle: &'static str,
    label: &'static str,
    kind: RuleKind,
}

const KNOWN_PROCESSES: &[MatchRule] = &[
    // Desktop organizers & Explorer / Shell hook tools that commonly conflict with Explorer desktop views.
    MatchRule { needle: "deskgo.exe", label: "腾讯桌面整理", kind: RuleKind::DesktopHook },
    MatchRule { needle: "tdesktop.exe", label: "腾讯桌面整理", kind: RuleKind::DesktopHook },
    MatchRule { needle: "coodesker.exe", label: "酷呆桌面", kind: RuleKind::DesktopHook },
    MatchRule { needle: "xiaozhidesktop.exe", label: "小智桌面", kind: RuleKind::DesktopHook },
    MatchRule { needle: "360desktop.exe", label: "360 桌面助手", kind: RuleKind::DesktopHook },
    MatchRule { needle: "360desktoplite.exe", label: "360 桌面助手", kind: RuleKind::DesktopHook },
    MatchRule { needle: "fences.exe", label: "Stardock Fences", kind: RuleKind::DesktopHook },
    MatchRule { needle: "wallpaper32.exe", label: "Wallpaper Engine", kind: RuleKind::DesktopHook },
    MatchRule { needle: "wallpaper64.exe", label: "Wallpaper Engine", kind: RuleKind::DesktopHook },
    MatchRule { needle: "lively.exe", label: "Lively Wallpaper", kind: RuleKind::DesktopHook },
    MatchRule { needle: "ep_dwm.exe", label: "ExplorerPatcher", kind: RuleKind::DesktopHook },
    MatchRule { needle: "windhawk.exe", label: "Windhawk", kind: RuleKind::DesktopHook },
    MatchRule { needle: "startallbackcfg.exe", label: "StartAllBack", kind: RuleKind::DesktopHook },
    MatchRule { needle: "translucenttb.exe", label: "TranslucentTB", kind: RuleKind::DesktopHook },
    MatchRule { needle: "roundedtb.exe", label: "RoundedTB", kind: RuleKind::DesktopHook },
    MatchRule { needle: "bitdock.exe", label: "BitDock", kind: RuleKind::DesktopHook },
    MatchRule { needle: "dock_64.exe", label: "MyDockFinder", kind: RuleKind::DesktopHook },
    MatchRule { needle: "rainmeter.exe", label: "Rainmeter", kind: RuleKind::DesktopHook },
    MatchRule { needle: "micaforeveryone.exe", label: "Mica For Everyone", kind: RuleKind::DesktopHook },
    // Security tools that may intercept unsigned Explorer DLL loading on first launch.
    MatchRule { needle: "360tray.exe", label: "360 安全卫士", kind: RuleKind::Security },
    MatchRule { needle: "360safe.exe", label: "360 安全卫士", kind: RuleKind::Security },
    MatchRule { needle: "hipstray.exe", label: "火绒安全", kind: RuleKind::Security },
    MatchRule { needle: "hipsdaemon.exe", label: "火绒安全", kind: RuleKind::Security },
    MatchRule { needle: "qqpctray.exe", label: "腾讯电脑管家", kind: RuleKind::Security },
];

const KNOWN_EXPLORER_MODULES: &[MatchRule] = &[
    MatchRule { needle: "desktopdock64.dll", label: "Stardock Fences", kind: RuleKind::DesktopHook },
    MatchRule { needle: "startallbackx64.dll", label: "StartAllBack", kind: RuleKind::DesktopHook },
    MatchRule { needle: "explorerpatcher.amd64.dll", label: "ExplorerPatcher", kind: RuleKind::DesktopHook },
    MatchRule { needle: "ep_dwm.dll", label: "ExplorerPatcher", kind: RuleKind::DesktopHook },
    MatchRule { needle: "ep_gui.dll", label: "ExplorerPatcher", kind: RuleKind::DesktopHook },
    MatchRule { needle: "windhawk.dll", label: "Windhawk", kind: RuleKind::DesktopHook },
    MatchRule { needle: "explorertap.dll", label: "TranslucentTB", kind: RuleKind::DesktopHook },
    MatchRule { needle: "oldnewexplorer64.dll", label: "OldNewExplorer", kind: RuleKind::DesktopHook },
    MatchRule { needle: "classicexplorer64.dll", label: "Open-Shell", kind: RuleKind::DesktopHook },
    MatchRule { needle: "startmenudll.dll", label: "Open-Shell", kind: RuleKind::DesktopHook },
];

struct SnapshotHandle(HANDLE);

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[derive(Debug)]
struct Facts {
    os: OsVersion,
    os_summary: String,
    arch: &'static str,
    shell_window_present: bool,
    desktop_view: Result<(), String>,
    remote_session: bool,
    processes: Vec<String>,
    explorer_modules: Vec<String>,
}

/// Guard portable/ZIP launches against running on unsupported pre-1809 Windows builds.
///
/// # Errors
/// Returns an explanatory message when the host OS is older than Windows 10 1809.
pub fn check_os_supported() -> Result<(), String> {
    let os = OsVersion::current();
    if is_supported_os(os) {
        return Ok(());
    }
    Err(format!(
        "当前系统不受支持：{}（最低要求 Windows 10 1809 / Build {} x64）。为避免导致资源管理器异常，LucidDesk 已取消启动。",
        crate::system_info::system().summary(),
        MIN_WINDOWS_BUILD
    ))
}

fn is_supported_os(os: OsVersion) -> bool {
    os.major == 0 || os.major > 10 || (os.major == 10 && os.build >= MIN_WINDOWS_BUILD)
}

fn is_windows_10_version(os: OsVersion) -> bool {
    os.major == 10 && os.build > 0 && os.build < WIN11_MIN_BUILD
}

/// Returns whether the host OS is Windows 10 (build < 22000).
#[must_use]
pub fn is_windows_10() -> bool {
    is_windows_10_version(OsVersion::current())
}

/// Executes `--install-preflight <report_path>`, writing a copyable UTF-8 CRLF report.
#[must_use]
pub fn run_install_preflight(report_path: &OsStr) -> ExitStatus {
    let facts = collect_facts();
    let (status, report) = evaluate(&facts);
    let _ = write_report(Path::new(report_path), &report);
    status
}

fn write_report(path: &Path, report: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    // UTF-8 with BOM + CRLF ensures Inno Setup's LoadStringsFromFile and Notepad decode Chinese reliably.
    let mut bytes = Vec::with_capacity(3 + report.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(report.as_bytes());
    fs::write(path, bytes)
}

fn collect_facts() -> Facts {
    let shell = unsafe { GetShellWindow() };
    let shell_window_present = !shell.is_null();
    let mut explorer_pid = 0;
    if shell_window_present {
        unsafe {
            GetWindowThreadProcessId(shell, &raw mut explorer_pid);
        }
    }
    let desktop_view = luciddesk_explorer::desktop_view().map(|_| ());
    let remote_session = unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0;
    Facts {
        os: OsVersion::current(),
        os_summary: crate::system_info::system().summary(),
        arch: std::env::consts::ARCH,
        shell_window_present,
        desktop_view,
        remote_session,
        processes: running_processes(),
        explorer_modules: loaded_modules(explorer_pid),
    }
}

fn utf16_cstr(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn running_processes() -> Vec<String> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let snapshot = SnapshotHandle(raw);
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(0);
    let mut names = BTreeSet::new();
    let mut ok = unsafe { Process32FirstW(snapshot.0, &raw mut entry) };
    while ok != 0 {
        let name = utf16_cstr(&entry.szExeFile);
        if !name.is_empty() {
            names.insert(name);
        }
        ok = unsafe { Process32NextW(snapshot.0, &raw mut entry) };
    }
    names.into_iter().collect()
}

fn loaded_modules(pid: u32) -> Vec<String> {
    if pid == 0 {
        return Vec::new();
    }
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
    if raw == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let snapshot = SnapshotHandle(raw);
    let mut entry: MODULEENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(size_of::<MODULEENTRY32W>()).unwrap_or(0);
    let mut names = BTreeSet::new();
    let mut ok = unsafe { Module32FirstW(snapshot.0, &raw mut entry) };
    while ok != 0 {
        let name = utf16_cstr(&entry.szModule);
        if !name.is_empty() {
            names.insert(name);
        }
        ok = unsafe { Module32NextW(snapshot.0, &raw mut entry) };
    }
    names.into_iter().collect()
}

fn collect_rule_matches(
    grouped: &mut Vec<(&'static str, Vec<String>)>,
    items: &[String],
    rules: &[MatchRule],
    kind: RuleKind,
) {
    for rule in rules.iter().filter(|r| r.kind == kind) {
        for item in items {
            if item.eq_ignore_ascii_case(rule.needle) {
                if let Some((_, list)) = grouped.iter_mut().find(|(label, _)| *label == rule.label)
                {
                    if !list.iter().any(|existing| existing.eq_ignore_ascii_case(item)) {
                        list.push(item.clone());
                    }
                } else {
                    grouped.push((rule.label, vec![item.clone()]));
                }
            }
        }
    }
}

fn group_matches(facts: &Facts, kind: RuleKind) -> Vec<(&'static str, Vec<String>)> {
    let mut grouped = Vec::new();
    collect_rule_matches(&mut grouped, &facts.processes, KNOWN_PROCESSES, kind);
    collect_rule_matches(
        &mut grouped,
        &facts.explorer_modules,
        KNOWN_EXPLORER_MODULES,
        kind,
    );
    grouped
}

fn evaluate(facts: &Facts) -> (ExitStatus, String) {
    let mut blockers: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    if facts.arch != "x86_64" {
        blockers.push(format!(
            "当前系统架构为 {}，LucidDesk 仅支持 64 位 x64（x86_64）Windows 系统。",
            facts.arch
        ));
    }
    if !is_supported_os(facts.os) {
        blockers.push(format!(
            "当前系统版本过低（{}），最低要求 Windows 10 1809（Build {}）x64 或更新版本。",
            facts.os_summary, MIN_WINDOWS_BUILD
        ));
    }

    if !facts.shell_window_present {
        warnings.push(
            "[桌面环境异常] 未检测到运行中的 Windows Explorer 桌面窗口（GetShellWindow 为空）。可能是资源管理器未运行或系统使用了非标准桌面外壳，继续安装可能无法正常加载面板。"
                .into(),
        );
    } else if let Err(error) = &facts.desktop_view {
        warnings.push(format!(
            "[桌面视图未就绪] 未检测到标准 Explorer 桌面图标视图（{error}）。可能存在精简系统、第三方桌面外壳或资源管理器异常，继续安装可能无法收纳桌面图标。"
        ));
    }

    for (label, items) in group_matches(facts, RuleKind::DesktopHook) {
        warnings.push(format!(
            "[桌面/系统挂钩冲突] 检测到 {label}（{}）：可能与 LucidDesk 争夺 Explorer 桌面视图或 DWM 合成层，容易导致黑屏、闪退或面板消失，建议先退出或卸载冲突工具后再安装。",
            items.join(", ")
        ));
    }

    for (label, items) in group_matches(facts, RuleKind::Security) {
        warnings.push(format!(
            "[安全软件提醒] 检测到 {label}（{}）：本版本为开源自编译构建（无商业代码签名），首次向资源管理器加载桌面组件时可能被拦截，如出现黑屏或面板未显示，请将 LucidDesk 安装目录加入白名单。",
            items.join(", ")
        ));
    }

    if facts.remote_session {
        warnings.push(
            "[远程桌面会话] 当前处于远程桌面（RDP）环境，图形合成与透明材质尚未完整验证，建议优先在本地桌面环境使用。"
                .into(),
        );
    }

    let status = if !blockers.is_empty() {
        ExitStatus::Blocked
    } else if !warnings.is_empty() {
        ExitStatus::Warning
    } else {
        ExitStatus::Ok
    };

    (status, format_report(facts, status, &blockers, &warnings))
}

fn format_report(
    facts: &Facts,
    status: ExitStatus,
    blockers: &[String],
    warnings: &[String],
) -> String {
    let desktop_status = if !facts.shell_window_present {
        "未检测到 Explorer Shell 窗口".to_string()
    } else {
        match &facts.desktop_view {
            Ok(()) => "正常 (Ready)".to_string(),
            Err(error) => format!("不可用 ({error})"),
        }
    };

    let mut lines = vec![
        "LucidDesk 安装环境预检报告 / Install Preflight Report".to_string(),
        format!(
            "安装包版本 / Version: {} ({})",
            env!("CARGO_PKG_VERSION"),
            env!("LUCIDDESK_BUILD_REVISION")
        ),
        format!("操作系统 / OS: {} ({})", facts.os_summary, facts.arch),
        format!("Explorer 桌面视图 / Desktop View: {desktop_status}"),
        format!(
            "远程桌面会话 / Remote Session: {}",
            if facts.remote_session { "是 / Yes" } else { "否 / No" }
        ),
    ];

    if !blockers.is_empty() {
        lines.push(String::new());
        lines.push("[不适配项（已阻止安装）/ Blocking Issues]".to_string());
        for item in blockers {
            lines.push(format!("- {item}"));
        }
    }
    if !warnings.is_empty() {
        lines.push(String::new());
        lines.push("[潜在冲突与风险提醒 / Potential Conflicts & Warnings]".to_string());
        for item in warnings {
            lines.push(format!("- {item}"));
        }
    }
    if status != ExitStatus::Ok {
        lines.push(String::new());
        lines.push("提示：可点击“复制信息”将此报告发送给开发者排查。".to_string());
    }
    lines.push(String::new());
    lines.join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_facts() -> Facts {
        Facts {
            os: OsVersion::new(10, 0, 0, 19045),
            os_summary: "Windows 10.0.19045.5011".into(),
            arch: "x86_64",
            shell_window_present: true,
            desktop_view: Ok(()),
            remote_session: false,
            processes: vec!["explorer.exe".into(), "notepad.exe".into()],
            explorer_modules: vec!["explorer.exe".into(), "shell32.dll".into()],
        }
    }

    #[test]
    fn clean_environment_passes_without_prompts() {
        let (status, report) = evaluate(&clean_facts());
        assert_eq!(status, ExitStatus::Ok);
        assert!(report.contains("Windows 10.0.19045.5011"));
        assert!(!report.contains("[不适配项"));
        assert!(!report.contains("[潜在冲突"));
        assert!(is_windows_10_version(OsVersion::new(10, 0, 0, 19045)));
        assert!(!is_windows_10_version(OsVersion::new(10, 0, 0, 22000)));
    }

    #[test]
    fn old_windows_10_build_is_blocked_with_copyable_report() {
        let mut facts = clean_facts();
        facts.os = OsVersion::new(10, 0, 0, 17134);
        facts.os_summary = "Windows 10.0.17134.1".into();
        let (status, report) = evaluate(&facts);
        assert_eq!(status, ExitStatus::Blocked);
        assert!(report.contains("17763"));
        assert!(report.contains("17134"));
        assert!(report.contains("\r\n"));
    }

    #[test]
    fn desktop_hook_and_security_conflicts_are_reported_and_deduplicated() {
        let mut facts = clean_facts();
        facts.processes.extend([
            "DeskGo.exe".into(),
            "TDesktop.exe".into(),
            "HipsTray.exe".into(),
            "HipsDaemon.exe".into(),
            "Fences.exe".into(),
            "wallpaper64.exe".into(),
        ]);
        facts.explorer_modules.extend([
            "DesktopDock64.dll".into(),
            "StartAllBackX64.dll".into(),
        ]);
        let (status, report) = evaluate(&facts);
        assert_eq!(status, ExitStatus::Warning);
        assert_eq!(report.matches("腾讯桌面整理").count(), 1);
        assert_eq!(report.matches("火绒安全").count(), 1);
        assert_eq!(report.matches("Stardock Fences").count(), 1);
        assert!(report.contains("DeskGo.exe, TDesktop.exe"));
        assert!(report.contains("HipsTray.exe, HipsDaemon.exe"));
        assert!(report.contains("Fences.exe, DesktopDock64.dll"));
        assert!(report.contains("StartAllBack（StartAllBackX64.dll）"));
        assert!(report.contains("Wallpaper Engine"));
    }

    #[test]
    fn missing_desktop_view_and_remote_session_produce_warnings() {
        let mut facts = clean_facts();
        facts.desktop_view = Err("Desktop view unavailable".into());
        facts.remote_session = true;
        let (status, report) = evaluate(&facts);
        assert_eq!(status, ExitStatus::Warning);
        assert!(report.contains("Desktop view unavailable"));
        assert!(report.contains("远程桌面"));
    }

    #[test]
    fn write_report_writes_utf8_bom_for_inno_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preflight.txt");
        write_report(&path, "测试报告\r\n第二行\r\n").unwrap();
        let raw = fs::read(&path).unwrap();
        assert!(raw.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(std::str::from_utf8(&raw[3..]).unwrap(), "测试报告\r\n第二行\r\n");
    }
}
