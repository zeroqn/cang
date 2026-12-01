//! The lease table: records, generation, expiry.
//!
//! Ticket 05's model, minus the network: a **set** upserted on
//! `(name, guest, addr, port)`, a 30s default TTL renewed by re-registering, and
//! expiry that bumps `generation` so a polling client cannot miss a service
//! disappearing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const TTL_DEFAULT_SECS: i64 = 30;
pub(crate) const TTL_MIN_SECS: i64 = 5;
pub(crate) const TTL_MAX_SECS: i64 = 600;

/// One endpoint as a client dials it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Endpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    /// The address a guest must dial. Registration may omit it, or send `auto`,
    /// in which case the daemon substitutes the guest-dialable address: the
    /// registrant cannot know the host's default-route gateway (ticket 08's
    /// blocking finding).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) addr: Option<String>,
    pub(crate) port: u16,
    #[serde(default = "default_proto")]
    pub(crate) proto: String,
    #[serde(default)]
    pub(crate) priority: u16,
    #[serde(default)]
    pub(crate) weight: u16,
}

fn default_proto() -> String {
    "tcp".to_owned()
}

impl Endpoint {
    fn asks_for_auto_addr(&self) -> bool {
        match self.addr.as_deref() {
            None => true,
            Some(value) => value.eq_ignore_ascii_case("auto"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Registration {
    pub(crate) name: String,
    pub(crate) guest: String,
    #[serde(default)]
    pub(crate) ttl_secs: Option<i64>,
    #[serde(default)]
    pub(crate) txt: BTreeMap<String, String>,
    pub(crate) endpoints: Vec<Endpoint>,
}

/// One row of the table, keyed by `(name, guest, addr, port)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    target: Option<String>,
    proto: String,
    priority: u16,
    weight: u16,
    txt: BTreeMap<String, String>,
    registered_at_unix_secs: i64,
    expires_at_unix_secs: i64,
}

/// The wire shape of one service in a discover response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ServiceView {
    pub(crate) name: String,
    pub(crate) fqdn: String,
    pub(crate) guest: String,
    pub(crate) endpoints: Vec<Endpoint>,
    pub(crate) txt: BTreeMap<String, String>,
    pub(crate) registered_at_unix_secs: i64,
    pub(crate) expires_at_unix_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Catalogue {
    pub(crate) generation: u64,
    pub(crate) services: Vec<ServiceView>,
}

/// What a `PUT /v1/register` answers: the record echoed back, not the whole
/// catalogue (amendment 4 on ticket 05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RegisterReply {
    pub(crate) generation: u64,
    pub(crate) service: ServiceView,
}

#[derive(Debug, Default)]
pub(crate) struct Store {
    rows: BTreeMap<(String, String, String, u16), Row>,
    generation: u64,
}

impl Store {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Drop expired rows, bumping the generation when anything went.
    pub(crate) fn reap(&mut self, now: i64) -> usize {
        let before = self.rows.len();
        self.rows.retain(|_, row| row.expires_at_unix_secs > now);
        let removed = before - self.rows.len();
        if removed > 0 {
            self.generation += 1;
        }
        removed
    }

    /// Insert or renew. Every endpoint of a registration shares the registration's
    /// `txt` (amendment 2: `txt` is service-level).
    pub(crate) fn register(
        &mut self,
        registration: &Registration,
        dial_addr: &str,
        ttl_secs: i64,
        now: i64,
    ) -> RegisterReply {
        let expires_at = now + ttl_secs;
        for endpoint in &registration.endpoints {
            let addr = match endpoint.asks_for_auto_addr() {
                true => dial_addr.to_owned(),
                false => endpoint
                    .addr
                    .clone()
                    .expect("a non-auto endpoint carries an address"),
            };
            let key = (
                registration.name.clone(),
                registration.guest.clone(),
                addr,
                endpoint.port,
            );
            self.rows.insert(
                key,
                Row {
                    target: endpoint
                        .target
                        .clone()
                        .or_else(|| Some("host.containers.internal".to_owned())),
                    proto: endpoint.proto.clone(),
                    priority: endpoint.priority,
                    weight: endpoint.weight,
                    txt: registration.txt.clone(),
                    registered_at_unix_secs: now,
                    expires_at_unix_secs: expires_at,
                },
            );
        }
        self.generation += 1;
        let service = self
            .service_view(&registration.name, &registration.guest)
            .expect("a just-registered service exists");
        RegisterReply {
            generation: self.generation,
            service,
        }
    }

    /// Remove every endpoint of `(name, guest)` - or of `(name, guest, port)`
    /// when a port is given. Returns the number removed.
    pub(crate) fn delete(&mut self, name: &str, guest: &str, port: Option<u16>) -> usize {
        let before = self.rows.len();
        self.rows.retain(|(row_name, row_guest, _, row_port), _| {
            let matches = row_name == name
                && row_guest == guest
                && port.is_none_or(|wanted| *row_port == wanted);
            !matches
        });
        let removed = before - self.rows.len();
        if removed > 0 {
            self.generation += 1;
        }
        removed
    }

    fn service_view(&self, name: &str, guest: &str) -> Option<ServiceView> {
        let mut endpoints = Vec::new();
        let mut txt = BTreeMap::new();
        let mut registered_at = i64::MAX;
        let mut expires_at = i64::MIN;
        for ((row_name, row_guest, addr, port), row) in &self.rows {
            if row_name != name || row_guest != guest {
                continue;
            }
            endpoints.push(Endpoint {
                target: row.target.clone(),
                addr: Some(addr.clone()),
                port: *port,
                proto: row.proto.clone(),
                priority: row.priority,
                weight: row.weight,
            });
            txt = row.txt.clone();
            registered_at = registered_at.min(row.registered_at_unix_secs);
            expires_at = expires_at.max(row.expires_at_unix_secs);
        }
        if endpoints.is_empty() {
            return None;
        }
        // `weight` then `priority`, so the first endpoint is the preferred one.
        endpoints.sort_by(|left, right| {
            left.weight
                .cmp(&right.weight)
                .then(left.priority.cmp(&right.priority))
                .then(left.port.cmp(&right.port))
        });
        Some(ServiceView {
            name: name.to_owned(),
            fqdn: fqdn_for(name),
            guest: guest.to_owned(),
            endpoints,
            txt,
            registered_at_unix_secs: registered_at,
            expires_at_unix_secs: expires_at,
        })
    }

    /// The catalogue `guest` may see. `None` means unfiltered; `"*"` is reserved
    /// for a service visible to every guest.
    pub(crate) fn catalogue(&mut self, guest: Option<&str>, now: i64) -> Catalogue {
        self.reap(now);
        let mut services = Vec::new();
        let mut seen: Vec<(String, String)> = Vec::new();
        for (name, row_guest, _, _) in self.rows.keys() {
            let visible = match guest {
                None => true,
                Some(who) => row_guest == who || row_guest == "*",
            };
            let key = (name.clone(), row_guest.clone());
            if !visible || seen.contains(&key) {
                continue;
            }
            if let Some(view) = self.service_view(name, row_guest) {
                seen.push(key);
                services.push(view);
            }
        }
        services.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.guest.cmp(&right.guest))
        });
        Catalogue {
            generation: self.generation,
            services,
        }
    }
}

/// `_foo._tcp.svc.cang.internal` - the DNS-SD-compatible name (amendment 6 fixes
/// the suffix, because the guide prints it).
pub(crate) fn fqdn_for(name: &str) -> String {
    format!("_{name}._tcp.svc.cang.internal")
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

pub(crate) fn clamp_ttl(requested: Option<i64>) -> Option<i64> {
    let ttl = requested.unwrap_or(TTL_DEFAULT_SECS);
    if (TTL_MIN_SECS..=TTL_MAX_SECS).contains(&ttl) {
        Some(ttl)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registration(name: &str, guest: &str, port: u16, txt: &[(&str, &str)]) -> Registration {
        Registration {
            name: name.to_owned(),
            guest: guest.to_owned(),
            ttl_secs: None,
            txt: txt
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            endpoints: vec![Endpoint {
                target: None,
                addr: None,
                port,
                proto: "tcp".to_owned(),
                priority: 0,
                weight: 0,
            }],
        }
    }

    #[test]
    fn an_omitted_address_is_filled_with_the_dialable_one() {
        let mut store = Store::default();
        store.register(
            &registration("foo", "cang-a", 9000, &[]),
            "10.0.0.1",
            30,
            100,
        );
        let catalogue = store.catalogue(Some("cang-a"), 100);
        assert_eq!(
            catalogue.services[0].endpoints[0].addr.as_deref(),
            Some("10.0.0.1"),
            "the registrant cannot know the gateway, so the daemon fills it in"
        );
    }

    #[test]
    fn an_explicit_address_wins_and_auto_means_the_dialable_one() {
        let mut store = Store::default();
        let mut explicit = registration("foo", "cang-a", 9000, &[]);
        explicit.endpoints[0].addr = Some("169.254.1.2".to_owned());
        store.register(&explicit, "10.0.0.1", 30, 100);
        let mut auto = registration("bar", "cang-a", 9001, &[]);
        auto.endpoints[0].addr = Some("AUTO".to_owned());
        store.register(&auto, "10.0.0.1", 30, 100);
        let catalogue = store.catalogue(Some("cang-a"), 100);
        let addrs: Vec<&str> = catalogue
            .services
            .iter()
            .map(|service| service.endpoints[0].addr.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(addrs, vec!["10.0.0.1", "169.254.1.2"]);
    }

    #[test]
    fn re_registering_renews_and_replaces_the_service_txt() {
        let mut store = Store::default();
        store.register(
            &registration("foo", "cang-a", 9000, &[("v", "1")]),
            "10.0.0.1",
            30,
            100,
        );
        store.register(
            &registration("foo", "cang-a", 9001, &[("v", "2")]),
            "10.0.0.1",
            30,
            110,
        );
        let catalogue = store.catalogue(Some("cang-a"), 111);
        assert_eq!(catalogue.services.len(), 1, "one service, two endpoints");
        assert_eq!(catalogue.services[0].endpoints.len(), 2);
        assert_eq!(
            catalogue.services[0].txt.get("v").map(String::as_str),
            Some("2"),
            "txt is service-level, so the second registration wins for both endpoints"
        );
        assert_eq!(catalogue.services[0].expires_at_unix_secs, 140);
    }

    #[test]
    fn expiry_removes_the_row_and_bumps_the_generation() {
        let mut store = Store::default();
        store.register(
            &registration("foo", "cang-a", 9000, &[]),
            "10.0.0.1",
            30,
            100,
        );
        let after_register = store.generation();
        assert_eq!(store.catalogue(Some("cang-a"), 129).services.len(), 1);
        assert_eq!(store.catalogue(Some("cang-a"), 131).services.len(), 0);
        assert!(
            store.generation() > after_register,
            "an expiry is a mutation, so a polling client cannot miss it"
        );
    }

    #[test]
    fn a_service_is_visible_to_its_label_a_wildcard_and_an_unfiltered_asker() {
        let mut store = Store::default();
        store.register(
            &registration("foo", "cang-a", 9000, &[]),
            "10.0.0.1",
            30,
            100,
        );
        store.register(&registration("shared", "*", 9100, &[]), "10.0.0.1", 30, 100);
        let mut names = |guest: Option<&str>| {
            let catalogue = store.catalogue(guest, 101);
            let mut names: Vec<String> = catalogue
                .services
                .iter()
                .map(|service| service.name.clone())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(Some("cang-a")), vec!["foo", "shared"]);
        assert_eq!(names(Some("cang-b")), vec!["shared"]);
        assert_eq!(names(None), vec!["foo", "shared"]);
    }

    #[test]
    fn delete_takes_one_port_or_every_endpoint_of_a_service() {
        let mut store = Store::default();
        store.register(
            &registration("foo", "cang-a", 9000, &[]),
            "10.0.0.1",
            30,
            100,
        );
        store.register(
            &registration("foo", "cang-a", 9001, &[]),
            "10.0.0.1",
            30,
            100,
        );
        assert_eq!(store.delete("foo", "cang-a", Some(9000)), 1);
        assert_eq!(
            store.catalogue(Some("cang-a"), 101).services[0]
                .endpoints
                .len(),
            1
        );
        assert_eq!(store.delete("foo", "cang-a", None), 1);
        assert!(store.catalogue(Some("cang-a"), 101).services.is_empty());
        assert_eq!(store.delete("foo", "cang-a", None), 0);
    }

    #[test]
    fn endpoints_are_ordered_by_weight_then_priority() {
        let mut store = Store::default();
        let mut first = registration("foo", "cang-a", 9000, &[]);
        first.endpoints[0].weight = 5;
        let mut second = registration("foo", "cang-a", 9001, &[]);
        second.endpoints[0].weight = 1;
        store.register(&first, "10.0.0.1", 30, 100);
        store.register(&second, "10.0.0.1", 30, 100);
        let catalogue = store.catalogue(Some("cang-a"), 101);
        assert_eq!(catalogue.services[0].endpoints[0].port, 9001);
    }

    #[test]
    fn ttl_is_clamped_to_the_published_range() {
        assert_eq!(clamp_ttl(None), Some(TTL_DEFAULT_SECS));
        assert_eq!(clamp_ttl(Some(5)), Some(5));
        assert_eq!(clamp_ttl(Some(600)), Some(600));
        assert_eq!(clamp_ttl(Some(4)), None);
        assert_eq!(clamp_ttl(Some(601)), None);
    }

    #[test]
    fn fqdn_uses_the_settled_suffix() {
        assert_eq!(fqdn_for("foo"), "_foo._tcp.svc.cang.internal");
    }
}
