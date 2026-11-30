//! 插件目录布局与发现。根 = 应用数据目录下 `plugins/`。
//!
//! ```text
//! plugins/
//!   <id>/                 插件目录：安装内容（plugin.json + 入口 + 插件自带文件）
//!     data/               宿主管理：插件私有数据（state.json 与私有文件；更新保留、卸载清除）
//!     logs/               宿主管理：插件日志（插件 stderr、协议违规与生命周期失败；更新保留）
//!     previous/<ts>/      宿主管理：上一代内容（只留一代，供回退）
//!     enabled             宿主管理：启用标记（空文件；存在即启用）
//!     source              宿主管理：安装来源（本地目录安装时记下的绝对路径，供「从来源更新」）
//!   _tmp-<唯一名>/        安装临时目录（下划线开头，反域名 id 不可能与之相撞；安装结束即清）
//!   _residue-<id>-<唯一名>/ 卸载时目录仍被占用而改名留下的残留；下次建运行时清掉，发现时跳过
//! ```
//! 顶层只有插件目录，无隐藏目录约定；宿主保留插件目录内的顶层名 [`RESERVED_TOP_LEVEL`]
//! （安装时拒收插件自带同名内容），其余空间归插件自由使用。

use std::path::{Path, PathBuf};

use atelyx_plugin_protocol::manifest::MANIFEST_FILE;

/// 宿主在插件目录内保留的顶层名（安装时拒收插件自带同名内容）。
pub(crate) const RESERVED_TOP_LEVEL: [&str; 5] =
    ["data", "logs", "previous", "enabled", "source"];
/// 换代时**原位保留**的宿主管理项：描述内容之外的状态（私有数据、日志、启用标记）。
/// 来源记录（`source`）描述的是当前内容从哪来，随内容换代——旧来源留在上一代里自然失效。
pub(crate) const PRESERVED_ON_UPDATE: [&str; 4] = ["data", "logs", "previous", "enabled"];
/// 安装临时目录前缀。用下划线开头：插件 id 为反域名（每段仅字母数字与 `-`），不可能以此开头。
pub(crate) const TEMP_PREFIX: &str = "_tmp-";
/// 卸载残留目录前缀：删除时目录仍被占用，改名留待下次启动清理；发现枚举恒跳过。
pub(crate) const RESIDUE_PREFIX: &str = "_residue-";

/// 插件目录 `<root>/<id>`。
pub(crate) fn plugin_dir(root: &Path, id: &str) -> PathBuf {
    root.join(id)
}

/// 插件私有数据目录 `<root>/<id>/data`。
pub(crate) fn data_dir(root: &Path, id: &str) -> PathBuf {
    plugin_dir(root, id).join("data")
}

/// 插件日志文件名（插件目录 `logs/` 内）。
pub(crate) const LOG_FILE: &str = "runtime.log";

/// 插件日志文件 `<root>/<id>/logs/runtime.log`（宿主写，插件不感知）。
pub(crate) fn log_file(root: &Path, id: &str) -> PathBuf {
    log_file_in(&plugin_dir(root, id))
}

/// 按插件目录取日志文件（实例侧只有插件目录，没有插件根）。
pub(crate) fn log_file_in(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("logs").join(LOG_FILE)
}

/// 上次装载版本记录文件名（插件目录 `logs/` 内，宿主写）。
pub(crate) const LOADED_VERSION_FILE: &str = "loaded-version";

/// 上次装载版本记录 `<root>/<id>/logs/loaded-version`：与日志同处保留区，换代后仍在。
pub(crate) fn loaded_version_file(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("logs").join(LOADED_VERSION_FILE)
}

/// 安装来源文件名（插件目录顶层，内容 = 源目录绝对路径）。
pub(crate) const SOURCE_NAME: &str = "source";

/// 安装来源文件 `<root>/<id>/source`。
pub(crate) fn source_file(root: &Path, id: &str) -> PathBuf {
    plugin_dir(root, id).join(SOURCE_NAME)
}

/// 读安装来源；未记录或读失败 = `None`（来源只是便利信息，不承载任何状态判定）。
pub(crate) fn read_source(root: &Path, id: &str) -> Option<String> {
    let text = std::fs::read_to_string(source_file(root, id)).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// 上一代内容根 `<root>/<id>/previous`（其下按代次分子目录，只保留一代）。
pub(crate) fn previous_dir(root: &Path, id: &str) -> PathBuf {
    plugin_dir(root, id).join("previous")
}

/// 启用标记 `<root>/<id>/enabled`。
pub(crate) fn enabled_marker(root: &Path, id: &str) -> PathBuf {
    plugin_dir(root, id).join("enabled")
}

/// 安装临时目录 `<root>/tmp-<唯一名>`。
pub(crate) fn temp_dir(root: &Path) -> PathBuf {
    root.join(format!("{TEMP_PREFIX}{}", nanoid::nanoid!()))
}

/// 卸载残留目录 `<root>/_residue-<id>-<唯一名>`：唯一名避免多次卸载 / 同名残留相撞。
pub(crate) fn residue_dir(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{RESIDUE_PREFIX}{id}-{}", nanoid::nanoid!()))
}

/// 插件当前是否启用（启用标记存在）。
pub(crate) fn is_enabled(root: &Path, id: &str) -> bool {
    enabled_marker(root, id).is_file()
}

/// 写 / 删启用标记。插件目录不存在即拒绝（未安装不得置启用）。
pub(crate) fn set_enabled(root: &Path, id: &str, on: bool) -> Result<(), String> {
    let marker = enabled_marker(root, id);
    if on {
        if !plugin_dir(root, id).is_dir() {
            return Err(format!("插件未安装：{id}"));
        }
        std::fs::write(&marker, b"").map_err(|e| format!("写入启用标记失败：{e}"))
    } else {
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除启用标记失败：{e}")),
        }
    }
}

/// 发现已安装插件：`<root>` 下根含 `plugin.json` 的顶层目录（安装临时目录跳过）。
/// 只做目录识别，manifest 合法性由上层逐个读取校验（非法项以可读错误呈现，不静默跳过）。
pub(crate) fn discover(root: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(TEMP_PREFIX) || name.starts_with(RESIDUE_PREFIX) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && path.join(MANIFEST_FILE).is_file() {
            found.push((name, path));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// 清掉遗留的安装临时目录（上次安装中途退出时可能残留）。
pub(crate) fn sweep_temp(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// 清掉上次卸载改名留下的残留目录；删不掉（句柄仍被占用）则留到下次启动，失败带错误本身落 stderr，不静默。
/// 幂等：目录已不存在视为已清；重复调用不影响正常插件目录。
pub(crate) fn sweep_residue(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with(RESIDUE_PREFIX) {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(&path) {
            eprintln!("[plugin] 清理卸载残留目录失败（{}）：{e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::test_support::TempDir;

    fn seed(root: &Path, id: &str) {
        let dir = plugin_dir(root, id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST_FILE), "{}").unwrap();
    }

    #[test]
    fn discovery_skips_temp_and_manifestless() {
        let tmp = TempDir::new("plugins-layout");
        let root: &Path = &tmp;
        seed(root, "com.a.one");
        seed(root, "com.a.two");
        // 安装临时目录即便含 manifest 也不算插件；无 manifest 的普通目录也不算
        let temp = temp_dir(root);
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::write(temp.join(MANIFEST_FILE), "{}").unwrap();
        std::fs::create_dir_all(plugin_dir(root, "com.a.none")).unwrap();
        let found: Vec<String> = discover(root).into_iter().map(|(id, _)| id).collect();
        assert_eq!(found, vec!["com.a.one", "com.a.two"]);
    }

    #[test]
    fn enabled_marker_lives_inside_plugin_dir() {
        let tmp = TempDir::new("plugins-enabled");
        let root: &Path = &tmp;
        // 未安装不得置启用
        assert!(set_enabled(root, "com.a.one", true).is_err());
        seed(root, "com.a.one");
        assert!(!is_enabled(root, "com.a.one"));
        set_enabled(root, "com.a.one", true).unwrap();
        assert!(is_enabled(root, "com.a.one"));
        assert!(enabled_marker(root, "com.a.one").is_file());
        set_enabled(root, "com.a.one", false).unwrap();
        assert!(!is_enabled(root, "com.a.one"));
        // 删除不存在的标记是空操作
        set_enabled(root, "com.a.missing", false).unwrap();
    }

    #[test]
    fn sweep_temp_removes_only_temp_dirs() {
        let tmp = TempDir::new("plugins-sweep");
        let root: &Path = &tmp;
        std::fs::create_dir_all(temp_dir(root)).unwrap();
        seed(root, "com.a.one");
        sweep_temp(root);
        assert_eq!(discover(root).len(), 1);
        assert!(plugin_dir(root, "com.a.one").exists());
    }

    #[test]
    fn discovery_skips_residue_dirs() {
        let tmp = TempDir::new("plugins-residue-discover");
        let root: &Path = &tmp;
        seed(root, "com.a.one");
        // 残留目录即便带 manifest 也不算插件
        let residue = residue_dir(root, "com.a.one");
        std::fs::create_dir_all(&residue).unwrap();
        std::fs::write(residue.join(MANIFEST_FILE), "{}").unwrap();
        let found: Vec<String> = discover(root).into_iter().map(|(id, _)| id).collect();
        assert_eq!(found, vec!["com.a.one"]);
    }

    #[test]
    fn sweep_residue_removes_only_residue_dirs() {
        let tmp = TempDir::new("plugins-residue-sweep");
        let root: &Path = &tmp;
        let residue = residue_dir(root, "com.a.one");
        std::fs::create_dir_all(&residue).unwrap();
        seed(root, "com.a.one");
        sweep_residue(root);
        assert!(!residue.exists(), "残留目录应被清掉");
        assert!(plugin_dir(root, "com.a.one").exists(), "正常插件目录不动");
        // 幂等：重复调用不报错、不动正常目录
        sweep_residue(root);
        assert_eq!(discover(root).len(), 1);
    }
}
