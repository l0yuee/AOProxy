//! `RuleModel` — 规则列表的 QAbstractListModel。
//!
//! QML ListView 绑定此模型，每行展示：名称、模式、监听地址、状态、字节统计。
//! `AppBridge::status_changed` 信号触发后调用 `refresh()` 更新数据。

use std::collections::HashMap;
use std::pin::Pin;

use cxx_qt_lib::QString;

use aoproxy_core::format::format_bytes;
use aoproxy_core::{i18n, RuleStatus};

// ─────────────────────── 行数据 ───────────────────────

/// 运行状态在界面上的标签，也是词条 `state.<标签>` 的后半段。
/// 规则列表与托盘菜单都用它，两处的说法不会对不上。
pub(super) fn status_tag(status: &RuleStatus) -> &'static str {
    match status {
        RuleStatus::Stopped => "stopped",
        RuleStatus::Starting => "starting",
        RuleStatus::Running => "running",
        RuleStatus::Failed(_) => "failed",
    }
}

/// 单条规则的快照，由 Engine 状态提取。
#[derive(Default, Clone, PartialEq)]
pub struct RuleRow {
    pub id: String,
    pub name: String,
    pub listen: String,
    pub detail: String,
    /// "stopped" / "starting" / "running" / "failed"
    pub status: String,
    /// 规则的开关。开着却没在跑，就是没启动成，原因见 `reason`。
    pub enabled: bool,
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// 正开着的连接数与累计连接数。
    pub active: u32,
    pub connections: u32,
    pub errors: u32,
    /// 认证没通过的次数。
    pub auth_failures: u32,
    /// 启动失败的原因，其他状态下为空。
    pub reason: String,
    /// 最近一次转发失败的时间与原因，没有则为空。日志默认是关的，界面上得说得出来。
    pub last_failure: String,
    /// 能跑、但多半不是本意的设置，一行一条。
    pub warnings: String,
}

/// 从 `old` 变到 `new` 要删哪几行、再插哪几行。删的是 `old` 里的下标，从后往前排；
/// 插的是 `new` 里的下标，从前往后排，照这个顺序逐个做即可。
///
/// 留下来的规则换了先后（在外面改了文件再载入）时返回 `None`，整表重置。
fn row_changes(old: &[RuleRow], new: &[RuleRow]) -> Option<(Vec<usize>, Vec<usize>)> {
    let missing_from = |rows: &[RuleRow], id: &str| !rows.iter().any(|r| r.id == id);
    let removed = (0..old.len()).rev().filter(|i| missing_from(new, &old[*i].id)).collect();
    let inserted = (0..new.len()).filter(|i| missing_from(old, &new[*i].id)).collect();
    let kept_old = old.iter().map(|r| &r.id).filter(|id| !missing_from(new, id));
    let kept_new = new.iter().map(|r| &r.id).filter(|id| !missing_from(old, id));
    kept_old.eq(kept_new).then_some((removed, inserted))
}

// ─────────────────────── Rust 状态 ───────────────────────

/// 不存引擎：它每次刷新时去共享上下文里取（见 [`RuleModelState::current_rows`]）。
#[derive(Default)]
pub struct RuleModelState {
    rows: Vec<RuleRow>,
    /// 行数的属性镜像。`rowCount()` 是函数，QML 的绑定不会因它的返回值
    /// 变化而重算；顶栏要显示「运行中 x / 总数」，总数就得是个带变更信号的
    /// 属性，否则增删规则后那个数字会一直停在旧值上。
    count: i32,
}

impl RuleModelState {
    /// 按配置中的规则顺序生成行；引擎的状态表只提供 `(id, 状态, 统计)`，
    /// 且无序，所以只用来按 ID 查状态。
    ///
    /// 引擎每次都去共享上下文里取：启动时配置读不出来就没有引擎，
    /// 要等设置页换上能读的配置文件才有。
    fn current_rows() -> Vec<RuleRow> {
        let Some(engine) = super::shared::engine() else {
            return Vec::new();
        };
        let mut statuses: HashMap<String, _> = engine
            .all_statuses()
            .into_iter()
            .map(|(id, status, snapshot)| (id, (status, snapshot)))
            .collect();
        engine
            .config()
            .rules
            .iter()
            .map(|rule| {
                let (status, snapshot) = statuses
                    .remove(&rule.id)
                    .unwrap_or_else(|| (RuleStatus::Stopped, Default::default()));
                let status_str = status_tag(&status).to_owned();
                RuleRow {
                    id: rule.id.clone(),
                    name: rule.name.clone(),
                    listen: rule.listen.clone(),
                    detail: rule.detail_str(),
                    status: status_str,
                    enabled: rule.enabled,
                    bytes_up: snapshot.bytes_up,
                    bytes_down: snapshot.bytes_down,
                    active: snapshot.active.max(0) as u32,
                    connections: snapshot.total as u32,
                    errors: snapshot.errors as u32,
                    auth_failures: snapshot.auth_failures as u32,
                    reason: match status {
                        RuleStatus::Failed(reason) => reason,
                        _ => String::new(),
                    },
                    last_failure: snapshot.last_failure.map_or_else(String::new, |f| {
                        i18n::tr_args(
                            "gui.last_failure",
                            &[("time", &f.time), ("reason", &f.reason)],
                        )
                    }),
                    warnings: rule.warnings().join("\n"),
                }
            })
            .collect()
    }
}

// ─────────────────────── cxx-qt 桥接 ───────────────────────

#[cxx_qt::bridge]
pub mod qobject {
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
        include!("cxx-qt-lib/qmodelindex.h");
        type QModelIndex = cxx_qt_lib::QModelIndex;
        include!("cxx-qt-lib/qvariant.h");
        type QVariant = cxx_qt_lib::QVariant;
        include!("cxx-qt-lib/qhash.h");
        type QHash_i32_QByteArray = cxx_qt_lib::QHash<cxx_qt_lib::QHashPair_i32_QByteArray>;
        include!("cxx-qt-lib/qlist.h");
        type QList_i32 = cxx_qt_lib::QList<i32>;

        /// 基类由 Qt 提供，cxx-qt-lib 0.7 未绑定，这里只声明类型名。
        type QAbstractListModel;
    }

    unsafe extern "RustQt" {
        /// 规则列表模型，继承自 QAbstractListModel。
        #[qobject]
        #[base = QAbstractListModel]
        #[qml_element]
        /// 当前行数。QML 侧读 `ruleModel.count`，别用 `rowCount()`：
        /// 后者是函数，绑定不会随它变化重算。
        #[qproperty(i32, count)]
        type RuleModel = super::RuleModelState;

        /// 重新从引擎拉取规则状态并通知视图。
        #[qinvokable]
        fn refresh(self: Pin<&mut RuleModel>);

        /// 某条规则在第几行，没有则为 -1。
        #[qinvokable]
        #[cxx_name = "rowOf"]
        fn row_of(self: &RuleModel, id: &QString) -> i32;
    }

    // ── QAbstractListModel 虚函数重写 ──
    // cxx_name 必须写成 Qt 的驼峰名，否则生成的 C++ 方法名对不上基类虚函数，
    // override 会报 C3668。
    unsafe extern "RustQt" {
        #[cxx_override]
        #[cxx_name = "rowCount"]
        fn row_count(self: &RuleModel, parent: &QModelIndex) -> i32;

        #[cxx_override]
        fn data(self: &RuleModel, index: &QModelIndex, role: i32) -> QVariant;

        #[cxx_override]
        #[cxx_name = "roleNames"]
        fn role_names(self: &RuleModel) -> QHash_i32_QByteArray;
    }

    // ── 从基类继承的增删行与重置通知 ──
    unsafe extern "RustQt" {
        #[inherit]
        #[cxx_name = "beginInsertRows"]
        fn begin_insert_rows(self: Pin<&mut RuleModel>, parent: &QModelIndex, first: i32, last: i32);

        #[inherit]
        #[cxx_name = "endInsertRows"]
        fn end_insert_rows(self: Pin<&mut RuleModel>);

        #[inherit]
        #[cxx_name = "beginRemoveRows"]
        fn begin_remove_rows(self: Pin<&mut RuleModel>, parent: &QModelIndex, first: i32, last: i32);

        #[inherit]
        #[cxx_name = "endRemoveRows"]
        fn end_remove_rows(self: Pin<&mut RuleModel>);

        #[inherit]
        #[cxx_name = "beginResetModel"]
        fn begin_reset_model(self: Pin<&mut RuleModel>);

        #[inherit]
        #[cxx_name = "endResetModel"]
        fn end_reset_model(self: Pin<&mut RuleModel>);

        #[inherit]
        fn index(self: &RuleModel, row: i32, column: i32, parent: &QModelIndex) -> QModelIndex;

        #[inherit]
        #[qsignal]
        #[cxx_name = "dataChanged"]
        fn data_changed(
            self: Pin<&mut RuleModel>,
            top_left: &QModelIndex,
            bottom_right: &QModelIndex,
            roles: &QList_i32,
        );
    }

    impl cxx_qt::Constructor<()> for RuleModel {}
}

use cxx_qt::CxxQtType;
use cxx_qt_lib::{QByteArray, QHash, QHashPair_i32_QByteArray, QList, QModelIndex, QVariant};

/// `Constructor<()>` 由 `Initialize` 的 blanket impl 提供，所以必须实现它。
/// 行数据等 QML 首次调用 `refresh()` 时再拉。
impl cxx_qt::Initialize for qobject::RuleModel {
    fn initialize(self: Pin<&mut Self>) {}
}

/// 角色编号，与 [`RuleModel::role_names`] 中注册的名字一一对应。
mod role {
    pub const ID: i32 = 0;
    pub const NAME: i32 = 1;
    pub const LISTEN: i32 = 2;
    pub const DETAIL: i32 = 3;
    pub const STATUS: i32 = 4;
    pub const BYTES_UP: i32 = 5;
    pub const BYTES_DOWN: i32 = 6;
    pub const CONNECTIONS: i32 = 7;
    pub const ERRORS: i32 = 8;
    pub const ENABLED: i32 = 9;
    pub const REASON: i32 = 10;
    pub const ACTIVE: i32 = 11;
    pub const AUTH_FAILURES: i32 = 12;
    pub const LAST_FAILURE: i32 = 13;
    pub const WARNINGS: i32 = 14;
}

impl qobject::RuleModel {
    /// 流量每两秒刷新一次。只通知真正变了的部分：整表重置会把卡片全部销毁重建，列表跳回
    /// 顶部，正按下去的按钮、键盘焦点也都丢了。
    fn refresh(mut self: Pin<&mut Self>) {
        let rows = RuleModelState::current_rows();
        let old = &self.as_ref().rows;
        if *old == rows {
            return;
        }
        let parent = QModelIndex::default();
        if let Some((removed, inserted)) = row_changes(old, &rows) {
            for i in removed {
                self.as_mut().begin_remove_rows(&parent, i as i32, i as i32);
                self.as_mut().rust_mut().rows.remove(i);
                self.as_mut().end_remove_rows();
            }
            for i in inserted {
                self.as_mut().begin_insert_rows(&parent, i as i32, i as i32);
                self.as_mut().rust_mut().rows.insert(i, rows[i].clone());
                self.as_mut().end_insert_rows();
            }
            let count = rows.len() as i32;
            self.as_mut().rust_mut().rows = rows;
            if count > 0 {
                let first = self.as_ref().index(0, 0, &parent);
                let last = self.as_ref().index(count - 1, 0, &parent);
                // 角色列表留空表示全部。
                self.as_mut().data_changed(&first, &last, &QList::default());
            }
        } else {
            self.as_mut().begin_reset_model();
            self.as_mut().rust_mut().rows = rows;
            self.as_mut().end_reset_model();
        }
        // 放在最后：属性变更信号会触发 QML 侧的绑定重算，此时行数据必须已经是新的。
        let count = self.as_ref().rows.len() as i32;
        self.set_count(count);
    }

    fn row_of(&self, id: &QString) -> i32 {
        let id = id.to_string();
        self.rust().rows.iter().position(|r| r.id == id).map_or(-1, |i| i as i32)
    }
}

// ── QAbstractListModel 实现 ──

impl qobject::RuleModel {
    /// 列表模型只有一层，顶层行数即规则数，子项行数为 0。
    fn row_count(&self, parent: &QModelIndex) -> i32 {
        if parent.is_valid() {
            return 0;
        }
        self.rust().rows.len() as i32
    }

    fn data(&self, index: &QModelIndex, role: i32) -> QVariant {
        let Some(r) = self.rust().rows.get(index.row() as usize) else {
            return QVariant::default();
        };
        match role {
            role::ID => QVariant::from(&QString::from(r.id.as_str())),
            role::NAME => QVariant::from(&QString::from(r.name.as_str())),
            role::LISTEN => QVariant::from(&QString::from(r.listen.as_str())),
            role::DETAIL => QVariant::from(&QString::from(r.detail.as_str())),
            role::STATUS => QVariant::from(&QString::from(r.status.as_str())),
            role::BYTES_UP => QVariant::from(&QString::from(format_bytes(r.bytes_up).as_str())),
            role::BYTES_DOWN => {
                QVariant::from(&QString::from(format_bytes(r.bytes_down).as_str()))
            }
            role::CONNECTIONS => QVariant::from(&r.connections),
            role::ERRORS => QVariant::from(&r.errors),
            role::ENABLED => QVariant::from(&r.enabled),
            role::REASON => QVariant::from(&QString::from(r.reason.as_str())),
            role::ACTIVE => QVariant::from(&r.active),
            role::AUTH_FAILURES => QVariant::from(&r.auth_failures),
            role::LAST_FAILURE => QVariant::from(&QString::from(r.last_failure.as_str())),
            role::WARNINGS => QVariant::from(&QString::from(r.warnings.as_str())),
            _ => QVariant::default(),
        }
    }

    /// QML 里以 `model.display_id` 等名字访问，须与 [`role`] 中的编号对应。
    fn role_names(&self) -> QHash<QHashPair_i32_QByteArray> {
        let mut names = QHash::<QHashPair_i32_QByteArray>::default();
        names.insert(role::ID, QByteArray::from("display_id"));
        names.insert(role::NAME, QByteArray::from("display_name"));
        names.insert(role::LISTEN, QByteArray::from("display_listen"));
        names.insert(role::DETAIL, QByteArray::from("display_detail"));
        names.insert(role::STATUS, QByteArray::from("display_status"));
        names.insert(role::BYTES_UP, QByteArray::from("display_bytes_up"));
        names.insert(role::BYTES_DOWN, QByteArray::from("display_bytes_down"));
        names.insert(role::CONNECTIONS, QByteArray::from("display_connections"));
        names.insert(role::ERRORS, QByteArray::from("display_errors"));
        names.insert(role::ENABLED, QByteArray::from("display_enabled"));
        names.insert(role::REASON, QByteArray::from("display_reason"));
        names.insert(role::ACTIVE, QByteArray::from("display_active"));
        names.insert(role::AUTH_FAILURES, QByteArray::from("display_auth_failures"));
        names.insert(role::LAST_FAILURE, QByteArray::from("display_last_failure"));
        names.insert(role::WARNINGS, QByteArray::from("display_warnings"));
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(ids: &str) -> Vec<RuleRow> {
        ids.chars()
            .map(|c| RuleRow { id: c.to_string(), ..Default::default() })
            .collect()
    }

    /// 照着给出的步骤做一遍，得到的必须正是新的那张表。
    #[test]
    fn row_changes_turn_the_old_list_into_the_new_one() {
        for (old, new) in [("", "a"), ("abc", "ac"), ("ac", "abc"), ("abc", "xbyz"), ("ab", "")] {
            let mut ids: Vec<char> = old.chars().collect();
            let target: Vec<char> = new.chars().collect();
            let (removed, inserted) = row_changes(&rows(old), &rows(new)).unwrap();
            for i in removed {
                ids.remove(i);
            }
            for i in inserted {
                ids.insert(i, target[i]);
            }
            assert_eq!(ids, target, "{old} -> {new}");
        }
        assert_eq!(row_changes(&rows("abc"), &rows("cab")), None);
    }
}
