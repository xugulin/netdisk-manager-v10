//! 小飞机网盘搜索与分类浏览。
//!
//! * 搜索：`GET /app/record/search/list`（`offset` 页码 / `limit` / `search` / `folderId` / `type=0`），
//!   网页端搜索框用 `RemoteSearch` 组件，结果项与文件列表同构；`folderId=0` 为全盘，
//!   指定目录时按目录内搜索。搜索索引由服务端维护，刚上传的文件可能延迟出现。
//! * 分类：网页端列表接口的 `type` 过滤（`0` 全部、`3` 视频、`7` 音频、`5` 图片、`4` 压缩包、
//!   `6` 其他、`1` 文件）；`doc`（文档）/ `app`（应用）网页端无对应 type，
//!   适配器取 `type=1` 后按扩展名本地筛选（最多 10 页）。

use crate::files;
use crate::FeijipanDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 关键词搜索（`dir` 为 `"/"` 或空 = 全盘）。
pub(crate) async fn search(
    drive: &FeijipanDrive,
    keyword: &str,
    dir: &str,
) -> Result<Vec<RemoteEntry>> {
    if keyword.trim().is_empty() {
        return Err(Error::other("搜索关键词不能为空"));
    }
    files::search(drive, keyword, dir).await
}

/// 分类浏览。
pub(crate) async fn category_list(drive: &FeijipanDrive, category: &str) -> Result<Vec<RemoteEntry>> {
    files::category(drive, category).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wp_drive::{Drive, DriveInit};

    fn temp_drive(tag: &str) -> (std::sync::Arc<dyn Drive>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wp-feijipan-{tag}-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = crate::create(DriveInit {
            id: "feijipan".into(),
            name: "小飞机网盘".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        (drive, dir)
    }

    #[test]
    fn empty_keyword_rejected_before_network() {
        let (drive, dir) = temp_drive("search-empty");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt.block_on(drive.search("   ", "/")).unwrap_err();
        assert!(e.to_string().contains("关键词"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_category_rejected_before_network() {
        let (drive, dir) = temp_drive("cat-unknown");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt.block_on(drive.category_list("nope")).unwrap_err();
        assert!(e.to_string().contains("不支持分类"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_parse_is_explicitly_unsupported() {
        let (drive, dir) = temp_drive("share-unsupported");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt
            .block_on(drive.share_info("https://share.feijipan.com/s/xxx", "ab12"))
            .unwrap_err();
        assert!(e.to_string().contains("未逆向") || e.to_string().contains("不支持"), "{e}");
        let e = rt
            .block_on(drive.save_shared("https://share.feijipan.com/s/xxx", "ab12", "/"))
            .unwrap_err();
        assert!(e.to_string().contains("未逆向") || e.to_string().contains("不支持"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_is_explicitly_unsupported() {
        let (drive, dir) = temp_drive("copy-unsupported");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 未登录也会先走到 copy 的 Unsupported 分支（不访问网络）
        let e = rt
            .block_on(drive.copy_entries(&["/a.txt".into()], "/b"))
            .unwrap_err();
        assert!(e.to_string().contains("复制") || e.to_string().contains("不支持"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
