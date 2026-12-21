//! Linux 无障碍树（AT-SPI2）探测：判断当前焦点能否输入文字、是否为密码框。
//! 只依赖标准 AT-SPI2 D-Bus 接口；不暴露无障碍信息的应用（如未开启辅助功能的 Chromium/Electron）
//! 会按“判断不了”处理，与 Windows/macOS 对自绘控件的处理一致。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::active_app_context::ActivationTarget;

const A11Y_BUS_DEST: &str = "org.a11y.Bus";
const A11Y_BUS_PATH: &str = "/org/a11y/bus";
const REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const REGISTRY_PATH: &str = "/org/a11y/atspi/registry";
const ACCESSIBLE_INTERFACE: &str = "org.a11y.atspi.Accessible";
const EVENT_OBJECT_INTERFACE: &str = "org.a11y.atspi.Event.Object";
const REGISTRY_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

const STATE_EDITABLE: usize = 7;
const STATE_FOCUSED: usize = 12;
const STATE_READ_ONLY: usize = 43;
const ROLE_PASSWORD_TEXT: u32 = 40;

const MAX_TRAVERSE_NODES: usize = 1500;
const MAX_TRAVERSE_DEPTH: usize = 40;

#[derive(Clone, Debug)]
struct FocusNode {
    editable: bool,
    sensitive: bool,
}

#[derive(Clone, Debug)]
struct FocusRecord {
    pid: u32,
    sender: String,
    path: String,
    app_name: String,
    window_title: String,
    node: FocusNode,
}

/// 焦点所在应用的身份信息，供无活动窗口桥接的 Wayland 会话记录上下文。
#[derive(Clone, Debug)]
pub(crate) struct FocusedApp {
    pub(crate) process_id: u32,
    pub(crate) app_name: String,
    pub(crate) window_title: String,
}

struct FocusMatch {
    node: FocusNode,
    bus: String,
    path: String,
}

static LATEST_FOCUS: LazyLock<Mutex<Option<FocusRecord>>> = LazyLock::new(|| Mutex::new(None));
static LISTENER_STARTED: LazyLock<()> = LazyLock::new(|| {
    let _ = std::thread::Builder::new()
        .name("sayit-atspi".to_string())
        .spawn(|| {
            let mut backoff = Duration::from_secs(2);
            loop {
                if listener_loop().is_err() {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                } else {
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });
});

fn a11y_address() -> Result<String, String> {
    let session = Connection::session().map_err(|error| format!("连接会话总线失败：{error}"))?;
    let reply = session
        .call_method(
            Some(A11Y_BUS_DEST),
            A11Y_BUS_PATH,
            Some(A11Y_BUS_DEST),
            "GetAddress",
            &(),
        )
        .map_err(|error| format!("获取 AT-SPI 总线地址失败：{error}"))?;
    reply
        .body()
        .deserialize::<String>()
        .map_err(|error| format!("解析 AT-SPI 总线地址失败：{error}"))
}

fn connect_a11y() -> Result<Connection, String> {
    let address = a11y_address()?;
    zbus::blocking::connection::Builder::address(address.as_str())
        .map_err(|error| format!("解析 AT-SPI 总线地址失败：{error}"))?
        .build()
        .map_err(|error| format!("连接 AT-SPI 总线失败：{error}"))
}

fn call_u32(conn: &Connection, bus: &str, path: &str, interface: &str, method: &str) -> Result<u32, String> {
    let reply = conn
        .call_method(Some(bus), path, Some(interface), method, &())
        .map_err(|error| format!("AT-SPI {method} 失败：{error}"))?;
    reply
        .body()
        .deserialize::<u32>()
        .map_err(|error| format!("解析 AT-SPI {method} 结果失败：{error}"))
}

fn call_string(conn: &Connection, bus: &str, path: &str, method: &str) -> Result<String, String> {
    let reply = conn
        .call_method(Some(bus), path, Some(ACCESSIBLE_INTERFACE), method, &())
        .map_err(|error| format!("AT-SPI {method} 失败：{error}"))?;
    reply
        .body()
        .deserialize::<String>()
        .map_err(|error| format!("解析 AT-SPI {method} 结果失败：{error}"))
}

fn accessible_name(conn: &Connection, bus: &str, path: &str) -> Option<String> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(ACCESSIBLE_INTERFACE, "Name"),
        )
        .ok()?;
    let value = reply.body().deserialize::<OwnedValue>().ok()?;
    super::portal::value_str(&value).filter(|name| !name.trim().is_empty())
}

fn accessible_parent(conn: &Connection, bus: &str, path: &str) -> Option<(String, String)> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(ACCESSIBLE_INTERFACE, "Parent"),
        )
        .ok()?;
    let value = reply.body().deserialize::<OwnedValue>().ok()?;
    let mut current: &Value<'_> = &value;
    while let Value::Value(inner) = current {
        current = inner;
    }
    let Value::Structure(structure) = current else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 2 {
        return None;
    }
    let parent_bus = match &fields[0] {
        Value::Str(name) => name.to_string(),
        _ => String::new(),
    };
    let parent_path = match &fields[1] {
        Value::ObjectPath(path) => path.to_string(),
        _ => return None,
    };
    Some((
        if parent_bus.is_empty() {
            bus.to_string()
        } else {
            parent_bus
        },
        parent_path,
    ))
}

fn resolve_names(conn: &Connection, bus: &str, path: &str) -> (String, String) {
    let mut app_name = accessible_name(conn, bus, REGISTRY_ROOT_PATH).unwrap_or_default();
    let mut window_title = String::new();
    let mut current_bus = bus.to_string();
    let mut current_path = path.to_string();
    for _ in 0..12 {
        let role_name = call_string(conn, &current_bus, &current_path, "GetRoleName")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let name = accessible_name(conn, &current_bus, &current_path).unwrap_or_default();
        if window_title.is_empty()
            && !name.is_empty()
            && (role_name.contains("frame")
                || role_name.contains("window")
                || role_name == "dialog"
                || role_name == "alert")
        {
            window_title = name.clone();
        }
        if app_name.is_empty() && !name.is_empty() && role_name.contains("application") {
            app_name = name;
        }
        let Some((parent_bus, parent_path)) = accessible_parent(conn, &current_bus, &current_path)
        else {
            break;
        };
        if parent_bus == current_bus && parent_path == current_path {
            break;
        }
        current_bus = parent_bus;
        current_path = parent_path;
    }
    (app_name, window_title)
}

fn get_state(conn: &Connection, bus: &str, path: &str) -> Result<Vec<u32>, String> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some(ACCESSIBLE_INTERFACE),
            "GetState",
            &(),
        )
        .map_err(|error| format!("AT-SPI GetState 失败：{error}"))?;
    reply
        .body()
        .deserialize::<Vec<u32>>()
        .map_err(|error| format!("解析 AT-SPI GetState 结果失败：{error}"))
}

fn get_interfaces(conn: &Connection, bus: &str, path: &str) -> Result<Vec<String>, String> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some(ACCESSIBLE_INTERFACE),
            "GetInterfaces",
            &(),
        )
        .map_err(|error| format!("AT-SPI GetInterfaces 失败：{error}"))?;
    reply
        .body()
        .deserialize::<Vec<String>>()
        .map_err(|error| format!("解析 AT-SPI GetInterfaces 结果失败：{error}"))
}

fn get_children(
    conn: &Connection,
    bus: &str,
    path: &str,
) -> Result<Vec<(String, OwnedObjectPath)>, String> {
    let reply = conn
        .call_method(
            Some(bus),
            path,
            Some(ACCESSIBLE_INTERFACE),
            "GetChildren",
            &(),
        )
        .map_err(|error| format!("AT-SPI GetChildren 失败：{error}"))?;
    reply
        .body()
        .deserialize::<Vec<(String, OwnedObjectPath)>>()
        .map_err(|error| format!("解析 AT-SPI GetChildren 结果失败：{error}"))
}

fn connection_pid(conn: &Connection, bus: &str) -> Option<u32> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(bus,),
        )
        .ok()?;
    reply.body().deserialize::<u32>().ok()
}

fn has_state(states: &[u32], bit: usize) -> bool {
    states
        .get(bit / 32)
        .is_some_and(|word| word & (1u32 << (bit % 32)) != 0)
}

struct Probe {
    focused: bool,
    node: FocusNode,
}

fn probe_object(conn: &Connection, bus: &str, path: &str) -> Result<Probe, String> {
    let states = get_state(conn, bus, path)?;
    let focused = has_state(&states, STATE_FOCUSED);
    if !focused {
        return Ok(Probe {
            focused: false,
            node: FocusNode {
                editable: false,
                sensitive: false,
            },
        });
    }
    let role = call_u32(conn, bus, path, ACCESSIBLE_INTERFACE, "GetRole").unwrap_or(0);
    let role_name = call_string(conn, bus, path, "GetRoleName").unwrap_or_default();
    let sensitive = role == ROLE_PASSWORD_TEXT
        || role_name.to_ascii_lowercase().contains("password");
    let interfaces = get_interfaces(conn, bus, path).unwrap_or_default();
    let editable = !sensitive
        && !has_state(&states, STATE_READ_ONLY)
        && (has_state(&states, STATE_EDITABLE)
            || interfaces.iter().any(|name| name == "EditableText"));
    Ok(Probe {
        focused: true,
        node: FocusNode {
            editable,
            sensitive,
        },
    })
}

fn traverse_for_focus(
    conn: &Connection,
    bus: &str,
    path: &str,
    depth: usize,
    budget: &mut usize,
) -> Option<FocusMatch> {
    if depth > MAX_TRAVERSE_DEPTH || *budget == 0 {
        return None;
    }
    *budget -= 1;
    if let Ok(probe) = probe_object(conn, bus, path) {
        if probe.focused {
            return Some(FocusMatch {
                node: probe.node,
                bus: bus.to_string(),
                path: path.to_string(),
            });
        }
    }
    let children = get_children(conn, bus, path).ok()?;
    for (child_bus, child_path) in children {
        let child_bus = if child_bus.is_empty() { bus } else { &child_bus };
        if let Some(found) =
            traverse_for_focus(conn, child_bus, child_path.as_str(), depth + 1, budget)
        {
            return Some(found);
        }
    }
    None
}

fn query_by_pid(conn: &Connection, pid: u32) -> Option<FocusRecord> {
    if pid == 0 {
        return None;
    }
    let apps = get_children(conn, REGISTRY_DEST, REGISTRY_ROOT_PATH).ok()?;
    for (bus, path) in apps {
        if connection_pid(conn, bus.as_str()) != Some(pid) {
            continue;
        }
        let mut budget = MAX_TRAVERSE_NODES;
        if let Some(found) = traverse_for_focus(conn, &bus, path.as_str(), 0, &mut budget) {
            let (app_name, window_title) = resolve_names(conn, &found.bus, &found.path);
            return Some(FocusRecord {
                pid,
                sender: found.bus,
                path: found.path,
                app_name,
                window_title,
                node: found.node,
            });
        }
    }
    None
}

fn query_focused_any(conn: &Connection) -> Option<FocusRecord> {
    let apps = get_children(conn, REGISTRY_DEST, REGISTRY_ROOT_PATH).ok()?;
    for (bus, path) in apps {
        let pid = connection_pid(conn, bus.as_str()).unwrap_or(0);
        if pid == 0 || pid == std::process::id() {
            continue;
        }
        let mut budget = MAX_TRAVERSE_NODES;
        if let Some(found) = traverse_for_focus(conn, &bus, path.as_str(), 0, &mut budget) {
            let (app_name, window_title) = resolve_names(conn, &found.bus, &found.path);
            return Some(FocusRecord {
                pid,
                sender: found.bus,
                path: found.path,
                app_name,
                window_title,
                node: found.node,
            });
        }
    }
    None
}

fn event_focus(conn: &Connection, sender: &str, path: &str) -> Option<FocusRecord> {
    let pid = connection_pid(conn, sender)?;
    let probe = probe_object(conn, sender, path).ok()?;
    if !probe.focused {
        return None;
    }
    let (app_name, window_title) = resolve_names(conn, sender, path);
    Some(FocusRecord {
        pid,
        sender: sender.to_string(),
        path: path.to_string(),
        app_name,
        window_title,
        node: probe.node,
    })
}

fn listener_loop() -> Result<(), String> {
    let conn = connect_a11y()?;
    conn.call_method(
        Some(REGISTRY_DEST),
        REGISTRY_PATH,
        Some("org.a11y.atspi.Registry"),
        "RegisterEvent",
        &("object:state-changed:focused", Vec::<String>::new(), ""),
    )
    .map_err(|error| format!("注册 AT-SPI 焦点事件失败：{error}"))?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(EVENT_OBJECT_INTERFACE)
        .map_err(|error| format!("构造 AT-SPI 事件规则失败：{error}"))?
        .member("StateChanged")
        .map_err(|error| format!("构造 AT-SPI 事件规则失败：{error}"))?
        .build();
    let mut events = MessageIterator::for_match_rule(rule, &conn, Some(64))
        .map_err(|error| format!("订阅 AT-SPI 焦点事件失败：{error}"))?;
    for message in &mut events {
        let Ok(message) = message else {
            break;
        };
        let header = message.header();
        let Some(sender) = header.sender().map(|name| name.to_string()) else {
            continue;
        };
        let Some(path) = header.path().map(|path| path.to_string()) else {
            continue;
        };
        let Ok((name, detail1, _detail2, _data, _props)) = message
            .body()
            .deserialize::<(String, i32, i32, OwnedValue, HashMap<String, OwnedValue>)>()
        else {
            continue;
        };
        if name != "focused" {
            continue;
        }
        if detail1 == 0 {
            let mut guard = LATEST_FOCUS.lock().unwrap_or_else(|error| error.into_inner());
            if guard
                .as_ref()
                .is_some_and(|record| record.sender == sender && record.path == path)
            {
                *guard = None;
            }
            continue;
        }
        if detail1 != 1 {
            continue;
        }
        let Some(record) = event_focus(&conn, &sender, &path) else {
            continue;
        };
        let mut guard = LATEST_FOCUS.lock().unwrap_or_else(|error| error.into_inner());
        *guard = Some(record);
    }
    Ok(())
}

/// 应用启动时调用，开始跟踪当前焦点控件。
pub(crate) fn start() {
    LazyLock::force(&LISTENER_STARTED);
}

fn focus_for_target(target: ActivationTarget) -> Option<FocusRecord> {
    if target.process_id == 0 {
        return None;
    }
    if let Ok(guard) = LATEST_FOCUS.lock() {
        if let Some(record) = guard.as_ref() {
            if record.pid == target.process_id {
                return Some(record.clone());
            }
        }
    }
    let conn = connect_a11y().ok()?;
    query_by_pid(&conn, target.process_id)
}

/// 当前焦点所在应用；优先使用监听结果，监听线程未启动或尚无事件时按需扫描无障碍树。
pub(crate) fn focused_app() -> Option<FocusedApp> {
    let record = LATEST_FOCUS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| {
            let conn = connect_a11y().ok()?;
            query_focused_any(&conn)
        })?;
    Some(FocusedApp {
        process_id: record.pid,
        app_name: record.app_name,
        window_title: record.window_title,
    })
}

pub(crate) fn focused_target_editability(target: ActivationTarget) -> Result<Option<bool>, String> {
    Ok(focus_for_target(target).map(|record| record.node.editable))
}

pub(crate) fn target_is_sensitive(target: ActivationTarget) -> bool {
    focus_for_target(target).is_some_and(|record| record.node.sensitive)
}

#[cfg(test)]
mod tests {
    use super::has_state;

    #[test]
    fn state_bits_use_little_endian_words() {
        let states = vec![(1 << 7) | (1 << 12), 1 << (43 - 32)];
        assert!(has_state(&states, 7));
        assert!(has_state(&states, 12));
        assert!(has_state(&states, 43));
        assert!(!has_state(&states, 25));
    }
}
