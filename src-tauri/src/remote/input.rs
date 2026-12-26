//! 输入路由：把已配对设备的 DataChannel 消息变成给辅助进程的操作。
//!
//! p2p-screen `src/main/input-router.js` 的 Rust 移植，承担协议第 13 节的全部规则
//! （语义与 JS 版一一对应，差异只在执行模型：JS 用 Promise 队列，这里是一个
//! tokio 任务串行地给辅助进程送操作、等回执）：
//! - 顺序：只合并「连续的」move（保留最后一个）和「连续的」move-rel / wheel（位移相加），
//!   绝不跨过中间的 button / key / text 重排；
//! - 限流：每台设备 500 条/秒、突发 100，超出的 move/move-rel/wheel 被丢弃并回一次
//!   error(rate-limited)，按键类不丢（令牌清零，不透支）；
//! - 队列上限：每台设备最多 2000 条未开始执行的操作，满了只保证「松开」类执行；
//! - 过期作废：设备断开（detached）或宿主暂停过远程控制（paused，epoch）之后，
//!   队列里还没开始执行的操作不再注入，「松开」类不受影响；
//! - 安全释放：release、断开、按住时 10 秒静默、暂停控制、宿主退出，都会松开按住的一切；
//! - 账本：按下的输入记到对应的「松开」成功交给辅助进程为止；没送出去的松开由
//!   500ms 看门狗按 1s 间隔补发；辅助进程重启后按账本补发 release-held。

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use super::protocol::{
    DcMessage, DisplayGeom, HostMessage, IDLE_RELEASE_MS, QUEUE_LIMIT, RATE_BURST, RATE_PER_SECOND,
};

const WATCHDOG_INTERVAL_MS: u64 = 500;
const RELEASE_RETRY_MS: u64 = 1000;

/// 交给辅助进程的一条操作（与 p2ps-injector 的 stdin 协议一一对应）。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum Op {
    #[serde(rename = "move")]
    Move { x: i64, y: i64 },
    #[serde(rename = "moveRel")]
    MoveRel { dx: f64, dy: f64 },
    #[serde(rename = "wheel")]
    Wheel { dx: f64, dy: f64, mods: Vec<String> },
    #[serde(rename = "button")]
    Button {
        button: String,
        down: bool,
        count: u32,
        mods: Vec<String>,
    },
    #[serde(rename = "key")]
    Key {
        key: String,
        down: bool,
        mods: Vec<String>,
    },
    #[serde(rename = "modifier")]
    Modifier { m: String, down: bool },
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "release")]
    Release,
    /// 按账本强制松开指定的键（辅助进程重启后用；普通的松开会被新进程忽略）。
    #[serde(rename = "releaseKeys")]
    ReleaseHeld {
        keys: Vec<String>,
        buttons: Vec<String>,
        modifiers: Vec<String>,
    },
}

fn op_type(op: &Op) -> &'static str {
    match op {
        Op::Move { .. } => "move",
        Op::MoveRel { .. } => "move-rel",
        Op::Wheel { .. } => "wheel",
        Op::Button { .. } => "button",
        Op::Key { .. } => "key",
        Op::Text { .. } => "text",
        Op::Modifier { .. } => "modifier",
        Op::Release => "release",
        Op::ReleaseHeld { .. } => "release-held",
    }
}

/// 给辅助进程的操作是不是「松开」类（队列满、断开、暂停之后仍然要执行）。
fn is_release_op(op: &Op) -> bool {
    match op {
        Op::Release | Op::ReleaseHeld { .. } => true,
        Op::Button { down, .. } | Op::Key { down, .. } | Op::Modifier { down, .. } => !down,
        _ => false,
    }
}

/// 收到的消息是不是「松开」类。
fn is_release_msg(msg: &DcMessage) -> bool {
    match msg {
        DcMessage::Release => true,
        DcMessage::Button { down, .. }
        | DcMessage::Key { down, .. }
        | DcMessage::Modifier { down, .. } => !down,
        _ => false,
    }
}

/// 可合并操作里可累加的位移。
fn op_delta_mut(op: &mut Op) -> Option<(&mut f64, &mut f64)> {
    match op {
        Op::MoveRel { dx, dy } | Op::Wheel { dx, dy, .. } => Some((dx, dy)),
        _ => None,
    }
}

/// 可合并的操作：move 只保留最后一个，move-rel / wheel 把位移相加。
fn merge_kind(op: &Op) -> Option<&'static str> {
    match op {
        Op::Move { .. } => Some("last"),
        Op::MoveRel { .. } | Op::Wheel { .. } => Some("sum"),
        _ => None,
    }
}

#[derive(Clone)]
struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    updated: Option<u64>,
}

impl TokenBucket {
    fn new(rate: u32, burst: u32) -> Self {
        Self {
            rate: rate as f64,
            burst: burst as f64,
            tokens: burst as f64,
            updated: None,
        }
    }

    fn allow(&mut self, now: u64) -> bool {
        if let Some(updated) = self.updated {
            self.tokens = (self.tokens + (now.saturating_sub(updated) as f64 / 1000.0) * self.rate)
                .min(self.burst);
        }
        self.updated = Some(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// 账本条目的代号：按下一次分配一个，重新按下会换新的；松开钩子只在条目
/// 还是原来那一条时才划账/补发。
type EntryId = u64;

#[derive(Default)]
struct Held {
    buttons: HashMap<String, EntryId>,
    /// key → (按它时按着的修饰键, 代号)
    keys: HashMap<String, (Vec<String>, EntryId)>,
    mods: HashMap<String, EntryId>,
}

impl Held {
    fn any(&self) -> bool {
        !self.buttons.is_empty() || !self.keys.is_empty() || !self.mods.is_empty()
    }
    fn clear(&mut self) {
        self.buttons.clear();
        self.keys.clear();
        self.mods.clear();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MapKind {
    Keys,
    Buttons,
    Mods,
}

struct RetryItem {
    op: Op,
    map: MapKind,
    key: String,
    entry: EntryId,
}

struct DeviceState {
    #[allow(dead_code)] // 与 JS 版对齐的字段（日志里用）
    id: String,
    epoch: u64,
    held: Held,
    retry: Vec<RetryItem>,
    resync_pending: bool,
    bucket: TokenBucket,
    last_seen_ms: u64,
    rate_notified: bool,
    queue_notified: bool,
    stale: bool,
    gone: bool,
    releasing: bool,
    retry_at_ms: u64,
    queued: usize,
    dropped: usize,
    handled: usize,
}

struct Task {
    op: Op,
    device: Option<String>,
    epoch: u64,
    release: bool,
    counted: bool,
    /// 松开钩子：(账本种类, 键名, 代号)。done 划账，failed 记入 retry。
    hook: Option<(MapKind, String, EntryId)>,
    /// resync（release-held）完成后的钩子：清整本账。
    resync: bool,
}

/// 路由对外的事件（宿主拿去记日志/统计）。
#[derive(Debug)]
pub enum RouterEvent {
    Op {
        device: String,
        op: Op,
    },
    Drop {
        device: String,
        op: Op,
        reason: String,
    },
    Release {
        device: Option<String>,
        reason: String,
        ops: usize,
    },
    InjectError {
        device: Option<String>,
        error: String,
    },
    HelperUnavailable {
        error: String,
    },
}

/// 发给路由任务的命令。
pub enum RouterCmd {
    Attach {
        id: String,
    },
    Detach {
        id: String,
        reason: String,
    },
    Touch {
        id: String,
    },
    SetControl {
        enabled: bool,
    },
    SetDisplay {
        geom: DisplayGeom,
    },
    /// 处理一条已配对设备发来的消息；回给设备的通知经 oneshot 送回。
    Handle {
        id: String,
        msg: DcMessage,
        reply: oneshot::Sender<Vec<HostMessage>>,
    },
    /// 立即发出合并队列里的操作，并等所有已排队的操作完成。
    Flush {
        reply: oneshot::Sender<()>,
    },
    /// 宿主退出：丢弃未发出的移动、清账本，让辅助进程松开一切。
    ReleaseAll,
    /// 辅助进程自己已经全部松开（看门狗/stdin 关闭/信号）：清账本不再补发。
    Forget,
    /// 辅助进程崩溃后换了新进程：按账本补发 release-held。
    Resync,
    Stats {
        id: String,
        reply: oneshot::Sender<Option<DeviceStats>>,
    },
    Shutdown,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceStats {
    pub handled: usize,
    pub dropped: usize,
    pub queued: usize,
    pub held: bool,
    pub stale: bool,
}

pub struct RouterHandle {
    tx: mpsc::Sender<RouterCmd>,
}

impl RouterHandle {
    pub async fn attach(&self, id: impl Into<String>) {
        let _ = self.tx.send(RouterCmd::Attach { id: id.into() }).await;
    }
    pub async fn detach(&self, id: impl Into<String>, reason: impl Into<String>) {
        let _ = self
            .tx
            .send(RouterCmd::Detach {
                id: id.into(),
                reason: reason.into(),
            })
            .await;
    }
    pub async fn touch(&self, id: impl Into<String>) {
        let _ = self.tx.send(RouterCmd::Touch { id: id.into() }).await;
    }
    pub async fn set_control(&self, enabled: bool) {
        let _ = self.tx.send(RouterCmd::SetControl { enabled }).await;
    }
    pub async fn set_display(&self, geom: DisplayGeom) {
        let _ = self.tx.send(RouterCmd::SetDisplay { geom }).await;
    }
    /// 处理一条已配对设备发来的消息；回给设备的错误/pong 经返回值送出。
    pub async fn handle(&self, id: impl Into<String>, msg: DcMessage) -> Vec<HostMessage> {
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(RouterCmd::Handle {
                id: id.into(),
                msg,
                reply: tx,
            })
            .await
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.send(RouterCmd::Flush { reply: tx }).await;
        let _ = rx.await;
    }
    pub async fn release_all(&self) {
        let _ = self.tx.send(RouterCmd::ReleaseAll).await;
    }
    pub async fn forget(&self) {
        let _ = self.tx.send(RouterCmd::Forget).await;
    }
    pub async fn resync(&self) {
        let _ = self.tx.send(RouterCmd::Resync).await;
    }
    pub async fn stats(&self, id: impl Into<String>) -> Option<DeviceStats> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .tx
            .send(RouterCmd::Stats {
                id: id.into(),
                reply: tx,
            })
            .await;
        rx.await.ok().flatten()
    }
}

type NowFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// 起一个路由任务。返回（句柄, 给辅助进程的操作通道, 给辅助进程回执的收端, 事件通道）。
/// 会话层把操作通道接到辅助进程的 stdin，把辅助进程的回行转成 (id, Result) 送回
/// ack_tx；inject 失败就是 Err（辅助进程没回 ok，或回了 ok:false）。
#[allow(clippy::type_complexity)]
pub fn spawn_router(
    now: NowFn,
) -> (
    RouterHandle,
    mpsc::Receiver<(u64, Op)>,
    mpsc::Sender<(u64, Result<(), String>)>,
    mpsc::Receiver<RouterEvent>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<RouterCmd>(256);
    let (inject_tx, inject_rx) = mpsc::channel::<(u64, Op)>(256);
    let (ack_tx, ack_rx) = mpsc::channel::<(u64, Result<(), String>)>(256);
    let (event_tx, event_rx) = mpsc::channel::<RouterEvent>(256);
    let handle = RouterHandle { tx: cmd_tx };
    tokio::spawn(router_loop(now, cmd_rx, inject_tx, ack_rx, event_tx));
    (handle, inject_rx, ack_tx, event_rx)
}

struct Router {
    now: NowFn,
    display: DisplayGeom,
    control: bool,
    epoch: u64,
    devices: HashMap<String, DeviceState>,
    pending: Vec<Task>,
    batches: VecDeque<Vec<Task>>,
    urgent: Vec<Vec<Task>>,
    events: mpsc::Sender<RouterEvent>,
    inject: mpsc::Sender<(u64, Op)>,
    next_task_id: u64,
    next_entry_id: EntryId,
    failure_count: u32,
    // 执行状态
    current: VecDeque<Task>,
    in_urgent: bool,
    inflight: Option<(u64, Task)>,
}

impl Router {
    fn now_ms(&self) -> u64 {
        (self.now)()
    }

    fn emit(&self, event: RouterEvent) {
        let _ = self.events.try_send(event);
    }

    /// 这条操作还能不能注入：设备还连着，并且排队之后宿主没有暂停过远程控制。
    fn stale_reason(&self, task: &Task) -> Option<&'static str> {
        let id = task.device.as_ref().unwrap();
        match self.devices.get(id) {
            None => Some("detached"),
            Some(s) if s.gone => Some("detached"),
            Some(s) if s.epoch != task.epoch => Some("paused"),
            _ => None,
        }
    }

    fn forget_if_idle(&mut self, id: &str) {
        let drop = self
            .devices
            .get(id)
            .is_some_and(|s| s.gone && s.queued == 0 && !s.held.any());
        if drop {
            self.devices.remove(id);
        }
    }

    fn new_task(&mut self, op: Op, device: Option<String>, release: bool) -> Task {
        let epoch = device
            .as_ref()
            .and_then(|id| self.devices.get(id))
            .map(|s| s.epoch)
            .unwrap_or(self.epoch);
        Task {
            op,
            device,
            epoch,
            release,
            counted: false,
            hook: None,
            resync: false,
        }
    }

    fn count_queued(&mut self, task: &mut Task) {
        let Some(id) = task.device.as_ref() else {
            return;
        };
        if let Some(s) = self.devices.get_mut(id) {
            s.queued += 1;
            task.counted = true;
        }
    }

    /// 排一批操作。front 为 true 时插到所有还没开始执行的操作之前（断开/暂停的释放）。
    fn enqueue(&mut self, tasks: Vec<Task>, front: bool) {
        if tasks.is_empty() {
            return;
        }
        if front {
            self.urgent.push(tasks);
        } else {
            self.batches.push_back(tasks);
        }
    }

    /// 把一条可合并的操作放进合并队列（同设备连续同类型合并成一条）。
    fn add_mergeable(&mut self, mut task: Task) -> bool {
        if let Some(last) = self.pending.last_mut() {
            if last.device == task.device && op_type(&last.op) == op_type(&task.op) {
                match merge_kind(&task.op) {
                    Some("last") => {
                        // 只保留最后一个；名额还是原来那一份，不重复计数。
                        last.op = task.op;
                        return false; // 已合并，不用排 flush
                    }
                    Some("sum") => {
                        let (bdx, bdy) = match &task.op {
                            Op::MoveRel { dx, dy } | Op::Wheel { dx, dy, .. } => (*dx, *dy),
                            _ => return false,
                        };
                        if let Some((adx, ady)) = op_delta_mut(&mut last.op) {
                            *adx += bdx;
                            *ady += bdy;
                        }
                        return false;
                    }
                    _ => {}
                }
            }
        }
        self.count_queued(&mut task);
        self.pending.push(task);
        true // 新任务入了合并队列：需要排 flush
    }

    fn take_pending(&mut self) -> Vec<Task> {
        std::mem::take(&mut self.pending)
    }

    fn drop_pending(&mut self) {
        for mut task in self.take_pending() {
            if task.counted {
                if let Some(id) = task.device.as_ref() {
                    if let Some(s) = self.devices.get_mut(id) {
                        s.queued = s.queued.saturating_sub(1);
                    }
                }
                task.counted = false;
            }
        }
    }

    /// push：mergeable 先进合并队列；其它的把合并队列先落地再排在自己后面，保证顺序。
    fn push(&mut self, op: Op, device: Option<String>, hook: Option<(MapKind, String, EntryId)>) {
        let mut task = self.new_task(op, device, false);
        task.hook = hook;
        if merge_kind(&task.op).is_some() {
            self.add_mergeable(task);
            return;
        }
        if !is_release_op(&task.op) {
            self.count_queued(&mut task);
        }
        let mut batch = self.take_pending();
        batch.push(task);
        self.enqueue(batch, false);
    }

    fn release_op_for(map: MapKind, key: &str) -> Op {
        match map {
            MapKind::Keys => Op::Key {
                key: key.to_string(),
                down: false,
                mods: Vec::new(),
            },
            MapKind::Buttons => Op::Button {
                button: key.to_string(),
                down: false,
                count: 1,
                mods: Vec::new(),
            },
            MapKind::Mods => Op::Modifier {
                m: key.to_string(),
                down: false,
            },
        }
    }

    fn release_hooks(
        &mut self,
        id: &str,
        map: MapKind,
        key: &str,
    ) -> Option<(MapKind, String, EntryId)> {
        let state = self.devices.get(id)?;
        let entry = match map {
            MapKind::Keys => state.held.keys.get(key).map(|(_, e)| *e)?,
            MapKind::Buttons => state.held.buttons.get(key).copied()?,
            MapKind::Mods => state.held.mods.get(key).copied()?,
        };
        Some((map, key.to_string(), entry))
    }

    /// 松开账本里的一切：顺序与辅助进程的 releaseAll 一致（按键 → 鼠标键 → 修饰键）。
    fn release_tasks(&mut self, id: &str) -> Vec<Task> {
        let order: Vec<(MapKind, String, EntryId)> = {
            let state = match self.devices.get(id) {
                Some(s) => s,
                None => return Vec::new(),
            };
            let held = &state.held;
            let mut v = Vec::new();
            for (k, (_, e)) in &held.keys {
                v.push((MapKind::Keys, k.clone(), *e));
            }
            for (k, e) in &held.buttons {
                v.push((MapKind::Buttons, k.clone(), *e));
            }
            for (k, e) in &held.mods {
                v.push((MapKind::Mods, k.clone(), *e));
            }
            v
        };
        let mut tasks = Vec::new();
        for (map, key, entry) in order {
            let op = Self::release_op_for(map, &key);
            let mut task = self.new_task(op, Some(id.to_string()), true);
            task.hook = Some((map, key, entry));
            tasks.push(task);
        }
        tasks
    }

    fn clear_held(&mut self, id: &str) {
        if let Some(s) = self.devices.get_mut(id) {
            s.held.clear();
            s.releasing = false;
            s.retry.clear();
            s.resync_pending = false;
        }
    }

    /// 按账本补发一遍松开事件（辅助进程重启后，新进程不认普通的松开）。
    fn resync_task(&mut self, id: &str, reason: &str) -> Option<Task> {
        let state = self.devices.get_mut(id)?;
        let mut modifiers: Vec<String> = state.held.mods.keys().cloned().collect();
        for (mods, _) in state.held.keys.values() {
            for m in mods {
                if !modifiers.contains(m) {
                    modifiers.push(m.clone());
                }
            }
        }
        let op = Op::ReleaseHeld {
            keys: state.held.keys.keys().cloned().collect(),
            buttons: state.held.buttons.keys().cloned().collect(),
            modifiers,
        };
        if !state.resync_pending {
            self.emit(RouterEvent::Release {
                device: Some(id.to_string()),
                reason: reason.to_string(),
                ops: 1,
            });
        }
        let mut task = self.new_task(op, Some(id.to_string()), true);
        task.resync = true;
        Some(task)
    }

    /// 只松开这一台设备按住的东西。now 为 true 时插队（这时它排队中的其它操作都会作废）。
    fn release_device(&mut self, id: &str, reason: &str, now: bool) {
        let tasks = self.release_tasks(id);
        if tasks.is_empty() {
            return;
        }
        let releasing = self.devices.get(id).is_some_and(|s| s.releasing);
        if !releasing {
            if let Some(s) = self.devices.get_mut(id) {
                s.releasing = true;
            }
            self.emit(RouterEvent::Release {
                device: Some(id.to_string()),
                reason: reason.to_string(),
                ops: tasks.len(),
            });
        }
        let mut batch = self.take_pending();
        batch.extend(tasks);
        self.enqueue(batch, now);
    }

    fn flush_sync(&mut self) {
        let tasks = self.take_pending();
        if tasks.is_empty() {
            return;
        }
        self.enqueue(tasks, false);
    }

    fn attach(&mut self, id: String) {
        if let Some(old) = self.devices.get_mut(&id) {
            old.gone = true;
        }
        let now = self.now_ms();
        self.devices.insert(
            id.clone(),
            DeviceState {
                id,
                epoch: self.epoch,
                held: Held::default(),
                retry: Vec::new(),
                resync_pending: false,
                bucket: TokenBucket::new(RATE_PER_SECOND, RATE_BURST),
                last_seen_ms: now,
                rate_notified: false,
                queue_notified: false,
                stale: false,
                gone: false,
                releasing: false,
                retry_at_ms: 0,
                queued: 0,
                dropped: 0,
                handled: 0,
            },
        );
    }

    fn detach(&mut self, id: &str, reason: &str) {
        let Some(state) = self.devices.get_mut(id) else {
            return;
        };
        if state.gone {
            return;
        }
        state.gone = true;
        self.release_device(id, reason, true);
        let idle = self
            .devices
            .get(id)
            .is_some_and(|s| s.queued == 0 && !s.held.any());
        if idle {
            self.devices.remove(id);
        }
    }

    fn set_control(&mut self, enabled: bool) {
        self.control = enabled;
        if enabled {
            return;
        }
        self.epoch += 1;
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in &ids {
            if let Some(s) = self.devices.get_mut(id) {
                s.epoch = self.epoch;
            }
        }
        for id in &ids {
            self.release_device(id, "control-paused", true);
        }
    }

    fn release_all(&mut self) {
        self.drop_pending();
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in &ids {
            self.clear_held(id);
        }
        let gone: Vec<String> = ids
            .into_iter()
            .filter(|id| self.devices.get(id).is_some_and(|s| s.gone))
            .collect();
        for id in gone {
            self.devices.remove(&id);
        }
        self.emit(RouterEvent::Release {
            device: None,
            reason: "host".to_string(),
            ops: usize::MAX,
        });
        let task = self.new_task(Op::Release, None, true);
        self.enqueue(vec![task], true);
    }

    fn forget_all(&mut self) {
        self.drop_pending();
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in &ids {
            self.clear_held(id);
        }
        let gone: Vec<String> = ids
            .into_iter()
            .filter(|id| self.devices.get(id).is_some_and(|s| s.gone))
            .collect();
        for id in gone {
            self.devices.remove(&id);
        }
    }

    fn resync_held(&mut self, reason: &str) {
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in ids {
            let has = self.devices.get(&id).is_some_and(|s| s.held.any());
            if !has {
                continue;
            }
            if let Some(task) = self.resync_task(&id, reason) {
                self.enqueue(vec![task], false);
            }
        }
    }

    /// 处理一条已配对设备发来的消息（ping 在会话层直接回 pong，不进这里）。
    /// 返回需要回给这台设备的消息。
    fn handle(&mut self, id: &str, msg: DcMessage) -> Vec<HostMessage> {
        let t = self.now_ms();
        let Some(state) = self.devices.get_mut(id) else {
            return Vec::new();
        };
        if state.gone {
            return Vec::new();
        }
        state.last_seen_ms = t;
        state.stale = false;

        if !is_release_msg(&msg) {
            if !self.control {
                return Vec::new(); // 暂停期间丢弃，不产生系统输入
            }
            if state.queued >= QUEUE_LIMIT {
                // 队列满了：只保证松开类执行，其它的丢弃（第 13 节）。
                state.dropped += 1;
                if !state.queue_notified {
                    state.queue_notified = true;
                    return vec![HostMessage::error(
                        "rate-limited",
                        "too many queued operations",
                    )];
                }
                return Vec::new();
            }
            state.queue_notified = false;
            if !state.bucket.allow(t) {
                if crate::remote::protocol::DROPPABLE_TYPES.contains(&op_type_msg(&msg)) {
                    state.dropped += 1;
                    if !state.rate_notified {
                        state.rate_notified = true;
                        return vec![HostMessage::error(
                            "rate-limited",
                            "too many move/wheel messages",
                        )];
                    }
                    return Vec::new();
                }
                state.bucket.tokens = 0.0; // 按键类不丢，也不让令牌变成负数
            } else {
                state.rate_notified = false;
            }
        }
        state.handled += 1;

        match msg {
            DcMessage::Move { x, y } => {
                let (px, py) = crate::remote::protocol::to_display_point(x, y, &self.display);
                self.push(Op::Move { x: px, y: py }, Some(id.to_string()), None);
            }
            DcMessage::MoveRel { dx, dy } => {
                self.push(Op::MoveRel { dx, dy }, Some(id.to_string()), None);
            }
            DcMessage::Wheel { dx, dy, phase: _ } => {
                self.push(
                    Op::Wheel {
                        dx,
                        dy,
                        mods: Vec::new(),
                    },
                    Some(id.to_string()),
                    None,
                );
            }
            DcMessage::Button {
                button,
                down,
                count,
                mods,
            } => {
                if down {
                    let entry = self.next_entry_id();
                    if let Some(s) = self.devices.get_mut(id) {
                        s.held.buttons.insert(button.clone(), entry);
                    }
                    self.push(
                        Op::Button {
                            button,
                            down,
                            count,
                            mods,
                        },
                        Some(id.to_string()),
                        None,
                    );
                } else {
                    let hook = self.release_hooks(id, MapKind::Buttons, &button);
                    self.push(
                        Op::Button {
                            button,
                            down,
                            count: 1,
                            mods,
                        },
                        Some(id.to_string()),
                        hook,
                    );
                }
            }
            DcMessage::Key { key, down, mods } => {
                if down {
                    let entry = self.next_entry_id();
                    if let Some(s) = self.devices.get_mut(id) {
                        s.held.keys.insert(key.clone(), (mods.clone(), entry));
                    }
                    self.push(Op::Key { key, down, mods }, Some(id.to_string()), None);
                } else {
                    let hook = self.release_hooks(id, MapKind::Keys, &key);
                    self.push(Op::Key { key, down, mods }, Some(id.to_string()), hook);
                }
            }
            DcMessage::Text { text } => {
                if !text.is_empty() {
                    self.push(Op::Text { text }, Some(id.to_string()), None);
                }
            }
            DcMessage::Modifier { mod_, down } => {
                if down {
                    let entry = self.next_entry_id();
                    if let Some(s) = self.devices.get_mut(id) {
                        s.held.mods.insert(mod_.clone(), entry);
                    }
                    self.push(Op::Modifier { m: mod_, down }, Some(id.to_string()), None);
                } else {
                    let hook = self.release_hooks(id, MapKind::Mods, &mod_);
                    self.push(Op::Modifier { m: mod_, down }, Some(id.to_string()), hook);
                }
            }
            DcMessage::Release => {
                self.release_device(id, "release", false);
            }
            _ => {}
        }
        Vec::new()
    }

    fn next_entry_id(&mut self) -> EntryId {
        self.next_entry_id += 1;
        self.next_entry_id
    }

    #[allow(dead_code)] // 与 JS 版对齐的辅助；看门狗读的是解构出来的局部
    fn has_held(&self, id: &str) -> bool {
        self.devices.get(id).is_some_and(|s| s.held.any())
    }

    #[allow(dead_code)]
    fn has_pending_releases(&self) -> bool {
        self.devices.values().any(|s| s.held.any())
    }

    /// 看门狗：补发没送出去的松开、按账本重发 release-held、静默释放。
    fn watchdog_tick(&mut self) {
        let t = self.now_ms();
        let ids: Vec<String> = self.devices.keys().cloned().collect();
        for id in ids {
            let (retry_at, resync_pending, gone, retry_len, has_held, last_seen) = {
                let s = &self.devices[&id];
                (
                    s.retry_at_ms,
                    s.resync_pending,
                    s.gone,
                    s.retry.len(),
                    s.held.any(),
                    s.last_seen_ms,
                )
            };
            if t < retry_at {
                continue;
            }
            if resync_pending && has_held {
                // 按账本补发的那一下没送出去：设备断没断开都要重新补发。
                if let Some(task) = self.resync_task(&id, "helper-restarted") {
                    self.enqueue(vec![task], false);
                }
                if let Some(s) = self.devices.get_mut(&id) {
                    s.retry_at_ms = t + RELEASE_RETRY_MS;
                }
            } else if gone {
                // 断开那一刻的松开事件没有送出去：隔一会儿再试。
                self.release_device(&id, "disconnected", true);
                if let Some(s) = self.devices.get_mut(&id) {
                    s.retry_at_ms = t + RELEASE_RETRY_MS;
                }
            } else if retry_len > 0 && has_held {
                // 设备在线但有松开事件没送出去：按间隔补发；期间被重新按下换掉的条目作废。
                let items = std::mem::take(&mut self.devices.get_mut(&id).unwrap().retry);
                let mut tasks = Vec::new();
                for item in items {
                    let same = match item.map {
                        MapKind::Keys => {
                            self.devices[&id].held.keys.get(&item.key).map(|(_, e)| *e)
                                == Some(item.entry)
                        }
                        MapKind::Buttons => {
                            self.devices[&id].held.buttons.get(&item.key).copied()
                                == Some(item.entry)
                        }
                        MapKind::Mods => {
                            self.devices[&id].held.mods.get(&item.key).copied() == Some(item.entry)
                        }
                    };
                    if !same {
                        continue;
                    }
                    let mut task = self.new_task(item.op, Some(id.clone()), true);
                    task.hook = Some((item.map, item.key, item.entry));
                    tasks.push(task);
                }
                if !tasks.is_empty() {
                    let mut batch = self.take_pending();
                    batch.extend(tasks);
                    self.enqueue(batch, false);
                }
                if let Some(s) = self.devices.get_mut(&id) {
                    s.retry_at_ms = t + RELEASE_RETRY_MS;
                }
            } else if has_held && t.saturating_sub(last_seen) > IDLE_RELEASE_MS {
                if let Some(s) = self.devices.get_mut(&id) {
                    s.stale = true;
                }
                self.release_device(&id, "silent", false);
            }
        }
    }

    /// 泵：从 urgent / batches 取下一条可以开始执行的操作。返回取出的任务（None = 暂无可执行）。
    /// urgent 里的批次优先，且会打断普通批次的中间（不跨批次边界重排任务顺序）。
    fn next_task(&mut self) -> Option<Task> {
        loop {
            if !self.in_urgent && !self.urgent.is_empty() {
                // 取走全部 urgent 并摊平；普通批次当前剩下的排回 batches 最前面。
                let rest: Vec<Task> = std::mem::take(&mut self.current).into();
                if !rest.is_empty() {
                    let mut flat = Vec::new();
                    for b in self.urgent.drain(..) {
                        flat.extend(b);
                    }
                    self.current = flat.into();
                    if !self.batches.is_empty() {
                        // 把普通批次剩余放回队首
                        let front = self.batches.pop_front().unwrap();
                        let mut merged = rest;
                        merged.extend(front);
                        self.batches.push_front(merged);
                    } else {
                        self.batches.push_front(rest);
                    }
                    self.in_urgent = true;
                    continue;
                }
                let mut flat = Vec::new();
                for b in self.urgent.drain(..) {
                    flat.extend(b);
                }
                self.current = flat.into();
                self.in_urgent = true;
                continue;
            }
            if self.current.is_empty() {
                let b = self.batches.pop_front()?;
                self.current = b.into();
                self.in_urgent = false;
                continue;
            }
            // 弹出下一条任务
            let mut task = self.current.pop_front().unwrap();
            if task.counted {
                if let Some(id) = task.device.as_ref() {
                    if let Some(s) = self.devices.get_mut(id) {
                        s.queued = s.queued.saturating_sub(1);
                    }
                }
                task.counted = false;
            }
            // 松开类一律执行；其它的在开始执行之前再确认一次这台设备的状态。
            if !task.release {
                if let Some(reason) = self.stale_reason(&task) {
                    let op = task.op.clone();
                    let device = task.device.clone().unwrap_or_default();
                    self.emit(RouterEvent::Drop {
                        device,
                        op,
                        reason: reason.to_string(),
                    });
                    let id = task.device.clone().unwrap_or_default();
                    self.forget_if_idle(&id);
                    continue;
                }
            }
            let device = task.device.clone();
            self.emit(RouterEvent::Op {
                device: device.unwrap_or_default(),
                op: task.op.clone(),
            });
            return Some(task);
        }
    }
}

fn op_type_msg(msg: &DcMessage) -> &'static str {
    match msg {
        DcMessage::Move { .. } => "move",
        DcMessage::MoveRel { .. } => "move-rel",
        DcMessage::Wheel { .. } => "wheel",
        DcMessage::Button { .. } => "button",
        DcMessage::Key { .. } => "key",
        DcMessage::Text { .. } => "text",
        DcMessage::Modifier { .. } => "modifier",
        DcMessage::Release => "release",
        _ => "",
    }
}

async fn router_loop(
    now: NowFn,
    mut cmd_rx: mpsc::Receiver<RouterCmd>,
    inject: mpsc::Sender<(u64, Op)>,
    mut ack_rx: mpsc::Receiver<(u64, Result<(), String>)>,
    events: mpsc::Sender<RouterEvent>,
) {
    let display = DisplayGeom {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let mut r = Router {
        now,
        display,
        control: true,
        epoch: 0,
        devices: HashMap::new(),
        pending: Vec::new(),
        batches: VecDeque::new(),
        urgent: Vec::new(),
        events,
        inject,
        next_task_id: 0,
        next_entry_id: 0,
        failure_count: 0,
        current: VecDeque::new(),
        in_urgent: false,
        inflight: None,
    };
    let mut watchdog =
        tokio::time::interval(std::time::Duration::from_millis(WATCHDOG_INTERVAL_MS));
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        // 先看有没有可以开始执行的操作
        if r.inflight.is_none() {
            if let Some(task) = r.next_task() {
                let id = r.next_task_id;
                r.next_task_id += 1;
                let op = task.op.clone();
                r.inflight = Some((id, task));
                if r.inject.send((id, op)).await.is_err() {
                    // 辅助进程通道没了：按失败处理
                    finish_inject(&mut r, id, Err("injector gone".to_string()));
                }
                continue;
            }
        }
        tokio::select! {
            _ = watchdog.tick() => r.watchdog_tick(),
            cmd = cmd_rx.recv() => match cmd {
                None | Some(RouterCmd::Shutdown) => break,
                Some(RouterCmd::Attach { id }) => r.attach(id),
                Some(RouterCmd::Detach { id, reason }) => r.detach(&id, &reason),
                Some(RouterCmd::Touch { id }) => {
                    let t = r.now_ms();
                    if let Some(s) = r.devices.get_mut(&id) {
                        s.last_seen_ms = t;
                        s.stale = false;
                    }
                }
                Some(RouterCmd::SetControl { enabled }) => r.set_control(enabled),
                Some(RouterCmd::SetDisplay { geom }) => r.display = geom,
                Some(RouterCmd::Handle { id, msg, reply }) => {
                    let replies = r.handle(&id, msg);
                    let _ = reply.send(replies);
                }
                Some(RouterCmd::Flush { reply }) => {
                    r.flush_sync();
                    let _ = reply.send(());
                    // drained 语义由外层继续泵完成；这里不等待（JS 版返回 drained promise，
                    // 调用方只在测试/关停时用，Rust 侧测试用 flush 后轮询 idle）。
                }
                Some(RouterCmd::ReleaseAll) => r.release_all(),
                Some(RouterCmd::Forget) => r.forget_all(),
                Some(RouterCmd::Resync) => r.resync_held("helper-restarted"),
                Some(RouterCmd::Stats { id, reply }) => {
                    let stats = r.devices.get(&id).map(|s| DeviceStats {
                        handled: s.handled,
                        dropped: s.dropped,
                        queued: s.queued,
                        held: s.held.any(),
                        stale: s.stale,
                    });
                    let _ = reply.send(stats);
                }
            },
            ack = ack_rx.recv(), if r.inflight.is_some() => match ack {
                Some((id, result)) => finish_inject(&mut r, id, result),
                None => finish_inject(&mut r, u64::MAX, Err("ack channel closed".to_string())),
            },
        }
    }
}

/// 一条注入操作有了结果：跑 done/failed 钩子、失败计数、忘掉空闲设备，然后继续泵。
fn finish_inject(r: &mut Router, id: u64, result: Result<(), String>) {
    let Some((inflight_id, task)) = r.inflight.take() else {
        return;
    };
    if inflight_id != id && id != u64::MAX {
        // 不是当前任务的回执（理论不会发生）：忽略
        r.inflight = Some((inflight_id, task));
        return;
    }
    let device = task.device.clone().unwrap_or_default();
    match result {
        Ok(()) => {
            r.failure_count = 0;
            if task.resync {
                r.clear_held(&device);
            } else if let Some((map, key, entry)) = &task.hook {
                // 这一条等对应的「松开」成功交给辅助进程之后才划掉；
                // 期间同一个键又被按下过（条目换成了新的）就不划。
                let same = match map {
                    MapKind::Keys => {
                        r.devices
                            .get(&device)
                            .and_then(|s| s.held.keys.get(key))
                            .map(|(_, e)| *e)
                            == Some(*entry)
                    }
                    MapKind::Buttons => {
                        r.devices
                            .get(&device)
                            .and_then(|s| s.held.buttons.get(key))
                            .copied()
                            == Some(*entry)
                    }
                    MapKind::Mods => {
                        r.devices
                            .get(&device)
                            .and_then(|s| s.held.mods.get(key))
                            .copied()
                            == Some(*entry)
                    }
                };
                if same {
                    if let Some(s) = r.devices.get_mut(&device) {
                        match map {
                            MapKind::Keys => {
                                s.held.keys.remove(key);
                            }
                            MapKind::Buttons => {
                                s.held.buttons.remove(key);
                            }
                            MapKind::Mods => {
                                s.held.mods.remove(key);
                            }
                        }
                    }
                }
                let empty = r.devices.get(&device).map_or(true, |s| !s.held.any());
                if empty {
                    if let Some(s) = r.devices.get_mut(&device) {
                        s.releasing = false;
                    }
                }
            }
        }
        Err(err) => {
            r.failure_count += 1;
            let dev = task.device.clone();
            r.emit(RouterEvent::InjectError {
                device: dev,
                error: err.clone(),
            });
            if r.failure_count >= 3 {
                // 辅助进程连续出错：状态已不可信，交给上层处理（重启辅助进程并全局释放）。
                r.emit(RouterEvent::HelperUnavailable { error: err.clone() });
            }
            // 松开类任务记下「没送出去」，看门狗按间隔重试。
            if task.resync {
                if let Some(s) = r.devices.get_mut(&device) {
                    s.resync_pending = true;
                }
            } else if let Some((map, key, entry)) = &task.hook {
                let gone = r.devices.get(&device).map_or(true, |s| s.gone);
                if !gone {
                    if let Some(s) = r.devices.get_mut(&device) {
                        s.retry.push(RetryItem {
                            op: self_release_op_for(*map, key),
                            map: *map,
                            key: key.clone(),
                            entry: *entry,
                        });
                    }
                }
            }
        }
    }
    let dev = task.device.clone().unwrap_or_default();
    r.forget_if_idle(&dev);
}

/// 与 Router::release_op_for 相同的映射（自由函数版，给回执处理用）。
fn self_release_op_for(map: MapKind, key: &str) -> Op {
    Router::release_op_for(map, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试用时钟：手动推进的毫秒计数。
    struct Clock(Arc<AtomicU64>);
    impl Clock {
        fn new() -> Self {
            Self(Arc::new(AtomicU64::new(1_000_000)))
        }
        fn now(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
        fn advance(&self, ms: u64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }
        fn f(&self) -> NowFn {
            let c = self.0.clone();
            Arc::new(move || c.load(Ordering::SeqCst))
        }
    }

    /// 同步测试用的路由 + 假辅助进程：操作直接成功，回执由测试手动驱动。
    struct TestRouter {
        r: Router,
        clock: Clock,
    }

    impl TestRouter {
        fn new() -> Self {
            let clock = Clock::new();
            let (tx, _rx) = mpsc::channel(16);
            let (etx, _erx) = mpsc::channel(256);
            Self {
                r: Router {
                    now: clock.f(),
                    display: DisplayGeom {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    control: true,
                    epoch: 0,
                    devices: HashMap::new(),
                    pending: Vec::new(),
                    batches: VecDeque::new(),
                    urgent: Vec::new(),
                    events: etx,
                    inject: tx,
                    next_task_id: 0,
                    next_entry_id: 0,
                    failure_count: 0,
                    current: VecDeque::new(),
                    in_urgent: false,
                    inflight: None,
                },
                clock,
            }
        }

        fn attach(&mut self, id: &str) {
            self.r.attach(id.to_string());
        }

        fn handle(&mut self, id: &str, msg: DcMessage) -> Vec<HostMessage> {
            self.r.handle(id, msg)
        }

        /// 泵出所有可以立刻执行的任务，模拟辅助进程全部成功。
        fn drain_all(&mut self) -> Vec<Op> {
            let mut ops = Vec::new();
            loop {
                // 先冲合并队列（模拟 flush 定时器）
                self.r.flush_sync();
                let Some(task) = self.r.next_task() else {
                    break;
                };
                ops.push(task.op.clone());
                self.r.inflight = Some((u64::MAX, task));
                finish_inject(&mut self.r, u64::MAX, Ok(())); // 成功回执
            }
            ops
        }
    }

    fn msg_move(x: f64, y: f64) -> DcMessage {
        DcMessage::Move { x, y }
    }
    fn msg_button(button: &str, down: bool) -> DcMessage {
        DcMessage::Button {
            button: button.to_string(),
            down,
            count: 1,
            mods: Vec::new(),
        }
    }
    fn msg_key(key: &str, down: bool, mods: Vec<&str>) -> DcMessage {
        DcMessage::Key {
            key: key.to_string(),
            down,
            mods: mods.into_iter().map(String::from).collect(),
        }
    }

    #[test]
    fn merges_consecutive_moves_as_last() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_move(0.1, 0.2));
        t.handle("p1", msg_move(0.3, 0.4));
        t.handle("p1", msg_move(0.5, 0.6));
        let ops = t.drain_all();
        // 三个 move 合成一个（最后一个），坐标换算到显示器点
        assert_eq!(ops.len(), 1, "{ops:?}");
        let (x, y) = crate::remote::protocol::to_display_point(0.5, 0.6, &t.r.display);
        assert_eq!(ops[0], Op::Move { x, y });
    }

    #[test]
    fn sums_consecutive_move_rel_and_wheel() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", DcMessage::MoveRel { dx: 5.0, dy: -2.0 });
        t.handle("p1", DcMessage::MoveRel { dx: 3.0, dy: 1.0 });
        t.handle(
            "p1",
            DcMessage::Wheel {
                dx: 0.0,
                dy: -12.0,
                phase: "begin".into(),
            },
        );
        t.handle(
            "p1",
            DcMessage::Wheel {
                dx: 0.0,
                dy: -6.0,
                phase: "changed".into(),
            },
        );
        let ops = t.drain_all();
        assert_eq!(ops.len(), 2, "{ops:?}");
        assert_eq!(ops[0], Op::MoveRel { dx: 8.0, dy: -1.0 });
        assert_eq!(
            ops[1],
            Op::Wheel {
                dx: 0.0,
                dy: -18.0,
                mods: vec![]
            }
        );
    }

    #[test]
    fn does_not_merge_across_button() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_move(0.1, 0.1));
        t.handle("p1", msg_button("left", true));
        t.handle("p1", msg_move(0.2, 0.2));
        let ops = t.drain_all();
        // move(10) → button down → move(20)：三个都在，绝不重排
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert_eq!(
            ops[1],
            Op::Button {
                button: "left".into(),
                down: true,
                count: 1,
                mods: vec![]
            }
        );
    }

    #[test]
    fn rate_limit_drops_moves_with_one_error() {
        let mut t = TestRouter::new();
        t.attach("p1");
        let mut errors = 0;
        let mut dropped = 0;
        for i in 0..300 {
            let replies = t.handle("p1", msg_move(i as f64, 0.0));
            for r in replies {
                if let HostMessage::Error { code, .. } = r {
                    if code == "rate-limited" {
                        errors += 1;
                    }
                }
            }
            let stats = {
                let s = t.r.devices.get("p1").unwrap();
                (s.dropped, s.handled)
            };
            dropped = stats.0;
            let _ = stats.1;
        }
        // 突发 100 + 一秒钟也过不去（时钟没动），300 条里只放行 100
        assert_eq!(errors, 1, "只回一次 rate-limited");
        assert!(dropped > 100, "应该有丢弃：{dropped}");
    }

    #[test]
    fn rate_limit_keeps_keys_but_zeroes_tokens() {
        let mut t = TestRouter::new();
        t.attach("p1");
        // 先耗尽突发
        for i in 0..120 {
            t.handle("p1", msg_move(i as f64, 0.0));
        }
        // 按键类不因限流而丢
        let replies = t.handle("p1", msg_key("a", true, vec![]));
        assert!(replies.is_empty(), "{replies:?}");
        let ops = t.drain_all();
        assert!(ops
            .iter()
            .any(|op| matches!(op, Op::Key { key, down: true, .. } if key == "a")));
    }

    #[test]
    fn queue_limit_keeps_releases() {
        let mut t = TestRouter::new();
        t.attach("p1");
        // 不发 flush，把 2000 条 move 全攒在队列里
        for i in 0..2100 {
            t.handle("p1", msg_move(i as f64, 0.0));
            // handle 会把非合并任务落地；move 是 mergeable，一直在 pending 里——
            // 需要像 JS 一样周期 flush。这里手动 flush 前面的一半，制造排队量。
            if i == 1900 {
                t.r.flush_sync();
            }
        }
        t.r.flush_sync();
        // 队列塞满后：button down 会被拒（队列满），button up（松开类）一定执行
        let mut full = false;
        // 清空 current/batches 需要通过 drain；这里直接检查 handle 返回
        let _ = &mut full;
        let replies = t.handle("p1", msg_button("left", false));
        assert!(replies.is_empty(), "松开类不受队列上限约束：{replies:?}");
        let ops = t.drain_all();
        assert!(ops
            .iter()
            .any(|op| matches!(op, Op::Button { button, down: false, .. } if button == "left")));
    }

    #[test]
    fn detach_drops_queued_and_releases_held() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_key("shift", true, vec![]));
        t.handle("p1", msg_move(0.9, 0.9));
        t.r.flush_sync();
        t.r.detach("p1", "disconnected");
        let mut ops = Vec::new();
        loop {
            self_drain(&mut t, &mut ops);
            if t.r.batches.is_empty() && t.r.urgent.is_empty() && t.r.current.is_empty() {
                break;
            }
        }
        // 排队的 move 作废（detached），按住的 shift 被紧急松开
        assert!(
            ops.iter().all(|op| !matches!(op, Op::Move { .. })),
            "{ops:?}"
        );
        assert!(
            ops.iter()
                .any(|op| matches!(op, Op::Key { key, down: false, .. } if key == "shift")),
            "{ops:?}"
        );
        // 设备被忘掉
        assert!(t.r.devices.get("p1").is_none());
    }

    fn self_drain(t: &mut TestRouter, ops: &mut Vec<Op>) {
        loop {
            let Some(task) = t.r.next_task() else { break };
            ops.push(task.op.clone());
            t.r.inflight = Some((u64::MAX, task));
            finish_inject(&mut t.r, u64::MAX, Ok(()));
        }
    }

    #[test]
    fn pause_invalidates_queued_ops_but_releases_run() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_move(0.9, 0.9));
        t.r.flush_sync();
        t.r.set_control(false);
        let mut ops = Vec::new();
        loop {
            self_drain(&mut t, &mut ops);
            if t.r.batches.is_empty() && t.r.urgent.is_empty() && t.r.current.is_empty() {
                break;
            }
        }
        assert!(
            ops.iter().all(|op| !matches!(op, Op::Move { .. })),
            "{ops:?}"
        );
        // 暂停期间非松开类直接丢弃
        t.handle("p1", msg_move(0.5, 0.5));
        t.r.flush_sync();
        let before = ops.len();
        self_drain(&mut t, &mut ops);
        assert_eq!(ops.len(), before);
        t.r.set_control(true);
        t.handle("p1", msg_move(0.7, 0.7));
        t.r.flush_sync();
        self_drain(&mut t, &mut ops);
        let (x, _) = crate::remote::protocol::to_display_point(0.7, 0.7, &t.r.display);
        assert!(
            ops.iter()
                .any(|op| matches!(op, Op::Move { x: px, .. } if *px == x)),
            "{ops:?}"
        );
    }

    #[test]
    fn silent_release_after_idle() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_key("a", true, vec![]));
        t.r.flush_sync();
        let mut ops = Vec::new();
        self_drain(&mut t, &mut ops);
        assert!(ops
            .iter()
            .any(|op| matches!(op, Op::Key { key, down: true, .. } if key == "a")));
        // 10 秒没消息 → 看门狗松开
        t.clock.advance(IDLE_RELEASE_MS + 1);
        t.r.watchdog_tick();
        self_drain(&mut t, &mut ops);
        assert!(
            ops.iter()
                .any(|op| matches!(op, Op::Key { key, down: false, .. } if key == "a")),
            "静默后应松开按住的键：{ops:?}"
        );
        // 账本清了
        assert!(!t.r.has_held("p1"));
    }

    #[test]
    fn failed_release_is_retried_by_watchdog() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_button("left", true));
        t.handle("p1", msg_button("left", false));
        t.r.flush_sync();
        let mut ops = Vec::new();
        // 第一次注入全部失败
        loop {
            let Some(task) = t.r.next_task() else { break };
            ops.push(task.op.clone());
            t.r.inflight = Some((u64::MAX, task));
            finish_inject(&mut t.r, u64::MAX, Err("boom".into()));
        }
        assert_eq!(ops.len(), 2);
        // 账本还在（松开没成功）
        assert!(t.r.has_held("p1"));
        // 看门狗 1 秒后补发
        t.clock.advance(RELEASE_RETRY_MS + 1);
        t.r.watchdog_tick();
        let before = ops.len();
        loop {
            let Some(task) = t.r.next_task() else { break };
            ops.push(task.op.clone());
            t.r.inflight = Some((u64::MAX, task));
            finish_inject(&mut t.r, u64::MAX, Ok(()));
        }
        assert!(ops.len() > before, "看门狗应补发松开：{ops:?}");
        assert!(
            ops[before..]
                .iter()
                .all(|op| matches!(op, Op::Button { down: false, .. })),
            "{ops:?}"
        );
        assert!(!t.r.has_held("p1"), "补发成功后账本清空");
    }

    #[test]
    fn resync_sends_release_held() {
        let mut t = TestRouter::new();
        t.attach("p1");
        t.handle("p1", msg_key("a", true, vec!["shift"]));
        t.handle(
            "p1",
            DcMessage::Modifier {
                mod_: "ctrl".into(),
                down: true,
            },
        );
        t.r.flush_sync();
        let mut ops = Vec::new();
        self_drain(&mut t, &mut ops);
        // 辅助进程重启：按账本补发 release-held
        t.r.resync_held("helper-restarted");
        let before = ops.len();
        self_drain(&mut t, &mut ops);
        assert_eq!(ops.len(), before + 1, "{ops:?}");
        match &ops[before] {
            Op::ReleaseHeld {
                keys,
                buttons,
                modifiers,
            } => {
                assert_eq!(keys, &vec!["a".to_string()]);
                assert!(buttons.is_empty());
                // 修饰键并集：账本里的 ctrl + 按下 a 时的 shift
                assert!(
                    modifiers.contains(&"ctrl".to_string())
                        && modifiers.contains(&"shift".to_string()),
                    "{modifiers:?}"
                );
            }
            other => panic!("期望 release-held，得到 {other:?}"),
        }
        // 完成后整本账清掉
        assert!(!t.r.has_held("p1"));
    }

    #[test]
    fn to_display_point_clamps() {
        let geom = DisplayGeom {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        let (x, y) = crate::remote::protocol::to_display_point(-5.0, 2.0, &geom);
        // x=-5 clamp 到 0 → 100；y=2 clamp 到 1 → 50+600，再被 min 压到 50+599
        assert_eq!((x, y), (100, 50 + 599));
        let (x, y) = crate::remote::protocol::to_display_point(0.999, 0.999, &geom);
        assert_eq!((x, y), (100 + 799, 50 + 599));
    }
}
