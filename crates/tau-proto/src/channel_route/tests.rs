use super::*;
use crate::{ConnectionId, ExtensionName};

#[test]
fn ambiguous_display_names_never_reparse_as_another_selector() {
    let instance = ExtensionName::parse("zulip-work").expect("instance");
    for (parts, wire) in [
        (
            vec![RouteSegment::Name("infra"), RouteSegment::Name("")],
            "zulip-work/infra/",
        ),
        (vec![RouteSegment::Name("dm:dpc")], "zulip-work/dm%3Adpc"),
        (
            vec![RouteSegment::Qualified {
                kind: "dm",
                value: "dpc",
            }],
            "zulip-work/dm:dpc",
        ),
        (
            vec![RouteSegment::Name("a/b%é")],
            "zulip-work/a%2Fb%25%C3%A9",
        ),
    ] {
        let locator = RouteLocator::new(&instance, &parts).expect("locator");
        assert_eq!(locator.as_str(), wire);
        assert_eq!(locator.to_string(), wire);
        assert_eq!(serde_json::to_value(&locator).expect("wire"), wire);
        assert_eq!(locator.message_address(), format!("!{wire}"));
        for address in [locator.message_address(), format!("!route:{wire}")] {
            assert_eq!(
                RouteLocator::parse_tool_address(&address),
                Ok(locator.clone())
            );
            assert!(serde_json::from_value::<RouteLocator>(serde_json::json!(address)).is_err());
        }
        let restored: RouteLocator =
            serde_json::from_value(serde_json::json!(wire)).expect("strict decode");
        assert_eq!(restored, locator);
        let decoded = restored.segments().collect::<Vec<_>>();
        let decoded = decoded
            .iter()
            .map(|(k, v)| {
                k.map_or(RouteSegment::Name(v), |kind| RouteSegment::Qualified {
                    kind,
                    value: v,
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(parts, decoded);
    }
    assert!(RouteLocator::parse_tool_address("!&session/@bob").is_err());
    for bad in [
        "ext",
        "ext/",
        "ext//a",
        "ext/a%2fb",
        "ext/dm:",
        "ext/%41",
        "ext/a%FF",
        "ext/%00",
    ] {
        assert!(
            serde_json::from_value::<RouteLocator>(serde_json::json!(bad)).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn native_ancestry_is_scoped_to_authenticated_installation_and_lifetime() {
    let bind = |instance, connection, bot: &str, path: &[&str], lifetime| {
        let native = NativeScope::new(
            vec!["workspace".into(), bot.into()],
            path.iter().map(|s| s.to_string()).collect(),
            lifetime,
        )
        .expect("scope");
        let bytes = crate::encode_message_to_vec(&native).expect("encode");
        ScopedResource::bind(
            ExtensionName::parse(instance).expect("instance"),
            &ConnectionId::parse(connection).expect("connection"),
            crate::decode_message_from_slice(&bytes).expect("decode"),
        )
    };
    let parent = bind("slack", "first", "bot", &["infra"], RouteLifetime::Stable);
    assert!(parent.covers(&bind(
        "slack",
        "next",
        "bot",
        &["infra", "root"],
        RouteLifetime::Stable
    )));
    for (instance, bot, channel) in [
        ("other", "bot", "infra"),
        ("slack", "newbot", "infra"),
        ("slack", "bot", "infrastructure"),
    ] {
        assert!(!parent.covers(&bind(
            instance,
            "first",
            bot,
            &[channel],
            RouteLifetime::Stable
        )));
    }
    let live = |c, id: &str, path: &[&str]| {
        bind(
            "gccp",
            c,
            "owner",
            path,
            RouteLifetime::Live {
                incarnation: id.into(),
            },
        )
    };
    let root = live("first", "1", &["conn-1"]);
    let child = &["conn-1", "thread"][..];
    assert!(root.covers(&live("first", "1", child)));
    assert!(!root.covers(&live("next", "1", child)));
    assert!(!root.covers(&live("first", "2", child)));
    assert!(!root.covers(&bind(
        "gccp",
        "first",
        "owner",
        child,
        RouteLifetime::Stable
    )));
    let invalid =
        serde_json::json!({"installation":["tenant"],"lineage":[],"lifetime":{"kind":"stable"}});
    assert!(serde_json::from_value::<NativeScope>(invalid).is_err());
}
