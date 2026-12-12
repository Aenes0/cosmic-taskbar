// SPDX-License-Identifier: GPL-3.0-only

//! The GPUs `net.hadess.SwitcherooControl` reports, for launching an app on the one it prefers.
//! The `switcheroo-control` crate moved to zbus 6 (`switcheroo-control-zbus`) at the pinned
//! dbus-settings-bindings; this crate is on zbus 5, so the three properties it needs are read here.

use std::collections::HashMap;

use zbus::zvariant::OwnedValue;

#[derive(Debug, Clone)]
pub struct Gpu {
    pub name: String,
    pub environment: HashMap<String, String>,
    pub default: bool,
    /// Part of what switcheroo reports; nothing reads it yet (the old crate's field was public API).
    #[allow(dead_code)]
    pub discrete: bool,
}

#[zbus::proxy(
    interface = "net.hadess.SwitcherooControl",
    default_service = "net.hadess.SwitcherooControl",
    default_path = "/net/hadess/SwitcherooControl"
)]
trait SwitcherooControl {
    #[zbus(property, name = "GPUs")]
    fn gpus(&self) -> zbus::Result<Vec<HashMap<String, OwnedValue>>>;

    #[zbus(property)]
    fn has_dual_gpu(&self) -> zbus::Result<bool>;
}

impl TryFrom<HashMap<String, OwnedValue>> for Gpu {
    type Error = zbus::zvariant::Error;

    fn try_from(value: HashMap<String, OwnedValue>) -> Result<Self, Self::Error> {
        use zbus::zvariant::Error::IncorrectType;
        let name = value.get("Name").ok_or(IncorrectType)?.try_clone()?.try_into()?;
        let environment: Vec<String> =
            value.get("Environment").ok_or(IncorrectType)?.try_clone()?.try_into()?;
        let environment = environment
            .chunks_exact(2)
            .map(|pair| (pair[0].clone(), pair[1].clone()))
            .collect();
        let default: bool = value.get("Default").ok_or(IncorrectType)?.try_into()?;
        let discrete = value
            .get("Discrete")
            .and_then(|v| v.try_into().ok())
            .unwrap_or(!default);

        Ok(Self { name, environment, default, discrete })
    }
}

/// The GPUs, when the machine has more than one; `None` when it has one, none, or no switcheroo.
pub async fn dual_gpus() -> Option<Vec<Gpu>> {
    let connection = zbus::Connection::system().await.ok()?;
    let proxy = SwitcherooControlProxy::new(&connection).await.ok()?;

    if !proxy.has_dual_gpu().await.ok()? {
        return None;
    }

    let gpus = proxy
        .gpus()
        .await
        .ok()?
        .into_iter()
        .map(Gpu::try_from)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if gpus.is_empty() {
        return None;
    }

    Some(gpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn owned(value: Value<'_>) -> OwnedValue {
        OwnedValue::try_from(value).expect("a value without file descriptors")
    }

    fn entry(
        name: Option<&str>,
        environment: &[&str],
        default: bool,
        discrete: Option<bool>,
    ) -> HashMap<String, OwnedValue> {
        let mut map = HashMap::new();
        if let Some(name) = name {
            map.insert("Name".to_owned(), owned(Value::from(name)));
        }
        let environment: Vec<String> = environment.iter().map(|s| (*s).to_owned()).collect();
        map.insert("Environment".to_owned(), owned(Value::from(environment)));
        map.insert("Default".to_owned(), owned(Value::from(default)));
        if let Some(discrete) = discrete {
            map.insert("Discrete".to_owned(), owned(Value::from(discrete)));
        }
        map
    }

    #[test]
    fn a_full_entry_becomes_the_gpu_it_describes() {
        let gpu = Gpu::try_from(entry(
            Some("NVIDIA GeForce"),
            &["DRI_PRIME", "1", "__GLX_VENDOR_LIBRARY_NAME", "nvidia"],
            false,
            Some(true),
        ))
        .unwrap();

        assert_eq!(gpu.name, "NVIDIA GeForce");
        assert_eq!(gpu.environment.len(), 2);
        assert_eq!(gpu.environment["DRI_PRIME"], "1");
        assert_eq!(gpu.environment["__GLX_VENDOR_LIBRARY_NAME"], "nvidia");
        assert!(!gpu.default);
        assert!(gpu.discrete);
    }

    #[test]
    fn an_odd_environment_drops_the_last_word() {
        let gpu = Gpu::try_from(entry(Some("iGPU"), &["A", "1", "B"], true, Some(false))).unwrap();

        assert_eq!(gpu.environment.len(), 1);
        assert_eq!(gpu.environment["A"], "1");
        assert!(!gpu.environment.contains_key("B"));
    }

    #[test]
    fn without_discrete_it_is_the_opposite_of_default() {
        let default = Gpu::try_from(entry(Some("a"), &[], true, None)).unwrap();
        let other = Gpu::try_from(entry(Some("b"), &[], false, None)).unwrap();

        assert!(!default.discrete);
        assert!(other.discrete);
    }

    #[test]
    fn an_entry_without_a_name_is_an_error() {
        assert!(Gpu::try_from(entry(None, &["A", "1"], true, Some(false))).is_err());
    }
}
