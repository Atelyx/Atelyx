//! 仓库维护任务：`docs` 重生成对外 API 参考，`fixtures` 重生成对拍快照，
//! `i18n` 打印界面词条缺失。
//! `cargo test --workspace` 会跑本 crate 的检查——文档落后于协议源码、或词条漏译即失败。

mod api_doc;
mod fixtures;
mod i18n;

use std::path::{Path, PathBuf};

/// 生成物（相对仓库根）。
const OUTPUT: &str = "docs/plugin-api.md";

/// 仓库根 = 本 crate 目录的上一级（编译期定位，不依赖当前目录）。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask 应位于仓库根下")
        .to_path_buf()
}

/// 生成 `docs/plugin-api.md` 的完整内容。
fn render_docs(root: &Path) -> String {
    api_doc::render(root).unwrap_or_else(|e| panic!("生成 API 参考失败：{e}"))
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("docs") => {
            let root = repo_root();
            let path = root.join(OUTPUT);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("创建文档目录失败");
            }
            std::fs::write(&path, render_docs(&root)).expect("写入文档失败");
            println!("已生成 {OUTPUT}");
        }
        Some("fixtures") => {
            let written = fixtures::regenerate(&repo_root()).unwrap_or_else(|e| panic!("{e}"));
            for path in written {
                println!("已重生成 {path}");
            }
        }
        Some("i18n") => {
            let root = repo_root();
            let mut failed = 0;
            for (code, keys) in i18n::report(&root) {
                if keys.is_empty() {
                    println!("{code}: 词条齐全");
                } else {
                    println!("{code}: 缺 {} 条", keys.len());
                    for key in keys {
                        println!("  {key}");
                    }
                    failed += 1;
                }
            }
            for (code, path) in i18n::CATALOGS {
                let mismatches = i18n::placeholder_mismatches(&root, path);
                if mismatches.is_empty() {
                    continue;
                }
                println!("{code}: 占位符不一致 {} 条", mismatches.len());
                for key in mismatches {
                    println!("  {key}");
                }
                failed += 1;
            }
            if failed > 0 {
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("用法：cargo run -p xtask -- docs | fixtures | i18n");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 提交物必须是当前源码的产物：协议加了控件 / 方法 / 字段而文档没重生成，门禁在这里失败。
    #[test]
    fn api_doc_is_current() {
        let root = repo_root();
        let expected = render_docs(&root);
        let actual = std::fs::read_to_string(root.join(OUTPUT)).unwrap_or_default();
        assert_eq!(
            actual, expected,
            "文档与协议源码不一致：运行 `cargo run -p xtask -- docs` 并提交结果"
        );
    }

    /// 词条锁：源码里每个 `i18n::t` 键都必须在四套译文目录内，且占位符一致。
    #[test]
    fn i18n_catalogs_cover_source_keys() {
        let root = repo_root();
        for (code, path) in i18n::CATALOGS {
            let missing = i18n::missing(&root, path);
            assert!(
                missing.is_empty(),
                "{code} 缺 {} 条词条（补 {path}）：\n{}",
                missing.len(),
                missing.join("\n")
            );
            let mismatches = i18n::placeholder_mismatches(&root, path);
            assert!(mismatches.is_empty(), "{code} 占位符与原文不一致：\n{}", mismatches.join("\n"));
        }
    }
}
