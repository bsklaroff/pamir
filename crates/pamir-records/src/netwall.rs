//! The netwall's part of the worker's config, as the netwall's tables take
//! it: each opening, and each destination the config denies. The control
//! role's `configure` asks this function of a config it would store, so a
//! worker never holds a config that the tables cannot take.

use std::num::NonZeroU16;

use pamir_identifiers::{Namespace, PodName};
use pamir_netwall::{Opening, Prefix, Serves};

use crate::messages::{MessageError, parse};
use crate::shared::schema::{WorkerConfig, opening};

/// The values of the netwall's tables that the worker's config gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetwallConfig {
    /// The operator's openings.
    pub openings: Vec<Opening>,
    /// The destinations the config names for the netwall to drop.
    pub denied: Vec<Prefix>,
}

/// The netwall's part of the worker's config.
pub fn netwall_config(config: &WorkerConfig) -> Result<NetwallConfig, MessageError> {
    let mut openings = Vec::new();
    for declared in &config.openings {
        let serves = match &declared.serves {
            Some(opening::Serves::OperatorPod(pod)) => Serves::OperatorPod {
                namespace: parse::<Namespace>("openings.operator_pod.namespace", &pod.namespace)?,
                pod: parse::<PodName>("openings.operator_pod.name", &pod.name)?,
            },
            Some(opening::Serves::Namespace(namespace)) => {
                Serves::Namespace(parse::<Namespace>("openings.namespace", namespace)?)
            }
            Some(opening::Serves::EveryPod(_)) => Serves::Node,
            None => {
                return Err(MessageError::Value {
                    field: "openings.serves",
                    reason: format!("the opening `{}` serves no pod", declared.name),
                });
            }
        };
        let port = u16::try_from(declared.port)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| MessageError::Value {
                field: "openings.port",
                reason: format!("{} is no port", declared.port),
            })?;
        openings.push(Opening {
            serves,
            destination: parse::<Prefix>("openings.destination", &declared.destination)?,
            port: port.get(),
        });
    }
    let denied = config
        .denied_destinations
        .iter()
        .map(|destination| parse::<Prefix>("denied_destinations", destination))
        .collect::<Result<_, _>>()?;
    Ok(NetwallConfig { openings, denied })
}
