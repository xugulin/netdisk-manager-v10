//! 城通网盘搜索。
//!
//! 网页端搜索复用 `/home/file/browse/list`：
//! * 根目录（`/`）→ 带 `location:"workspace"` + `keyword`，全工作空间搜索；
//! * 指定目录 → 带 `folder_id` + `keyword`（不带 `location`），**仅该目录直接子项**
//!   （服务端行为，非递归）；结果路径用目录树还原。
//!
//! 具体实现见 [`crate::files::search_entries`]（与列表共用分页/条目映射）。

pub(crate) use crate::files::search_entries;
