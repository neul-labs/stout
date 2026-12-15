use proptest::prelude::*;
use std::cmp::Ordering::{self, Equal, Greater, Less};
use stout_audit::compare_versions;

fn version(family: u8, a: u16, b: u16, c: u16, n: u16) -> String {
    match family {
        0 => format!("{a}.{b}.{c}"),
        1 => format!("{a}.{b}.{c}_{n}"),
        2 => format!("{a}.{b}.{c}-alpha{n}"),
        3 => format!("{a}.{b}.{c}-beta{n}"),
        4 => format!("{a}.{b}.{c}-rc{n}"),
        5 => format!("{a}.{b}.{c}{}", ['u', 'v', 'w'][usize::from(n % 3)]),
        _ => format!("{a}.{b}.{c},{n:06}"),
    }
}

fn version_triples() -> impl Strategy<Value = (String, String, String)> {
    // Exercise ordering within each version family. Mixed-family ordering is
    // intentionally not implied by this property; see #45 and #46.
    let components = (0u16..100, 0u16..100, 0u16..100, 0u16..10);
    let independent = (0u8..7, components.clone(), components.clone(), components).prop_map(
        |(family, (a, b, c, x), (d, e, f, y), (g, h, i, z))| {
            (
                version(family, a, b, c, x),
                version(family, d, e, f, y),
                version(family, g, h, i, z),
            )
        },
    );
    // Explicitly sample shared prefixes so suffix and revision comparisons
    // do not depend on a collision between three independently generated versions.
    let shared = (
        1u8..7,
        0u16..100,
        0u16..100,
        0u16..100,
        0u16..10,
        0u16..10,
        0u16..10,
    )
        .prop_map(|(family, a, b, c, x, y, z)| {
            (
                version(family, a, b, c, x),
                version(family, a, b, c, y),
                version(family, a, b, c, z),
            )
        });
    prop_oneof![independent, shared]
}

proptest! {
    #[test]
    fn version_order_is_reflexive_and_reverses(
        (a, b, _) in version_triples()
    ) {
        prop_assert_eq!(compare_versions(&a, &a), Equal);
        prop_assert_eq!(compare_versions(&a, &b), compare_versions(&b, &a).reverse());
    }

    #[test]
    fn version_order_is_transitive_within_a_family(
        (a, b, c) in version_triples()
    ) {
        let ab = compare_versions(&a, &b);
        let bc = compare_versions(&b, &c);
        let ac = compare_versions(&a, &c);
        if ab != Greater && bc != Greater {
            prop_assert!(ac != Greater, "{a} <= {b} <= {c}, but {a} > {c}");
        }
        if ab != Less && bc != Less {
            prop_assert!(ac != Less, "{a} >= {b} >= {c}, but {a} < {c}");
        }
    }
}

#[test]
fn compares_release_history() {
    // Released versions for packages shipped by Homebrew. Each sequence is
    // chronological within one release line, not inferred by sorting strings.
    // Verified against git tags in git/git, python/cpython, nodejs/node,
    // curl/curl, BurntSushi/ripgrep, and openssl/openssl.
    let groups: &[(&str, &[&str])] = &[
        (
            "git",
            &["2.43.0", "2.43.1", "2.43.2", "2.43.3", "2.43.4", "2.43.5"],
        ),
        (
            "python@3.12",
            &["3.12.0", "3.12.1", "3.12.2", "3.12.3", "3.12.4", "3.12.5"],
        ),
        (
            "node@20",
            &[
                "20.10.0", "20.11.0", "20.11.1", "20.12.0", "20.12.1", "20.12.2",
            ],
        ),
        (
            "curl",
            &[
                "8.0.0", "8.0.1", "8.1.0", "8.1.1", "8.1.2", "8.2.0", "8.2.1",
            ],
        ),
        (
            "ripgrep",
            &[
                "12.0.0", "12.0.1", "12.1.0", "12.1.1", "13.0.0", "14.0.0", "14.0.1", "14.0.2",
                "14.0.3", "14.1.0", "14.1.1",
            ],
        ),
        ("openssl@1.1", &["1.1.1t", "1.1.1u", "1.1.1v", "1.1.1w"]),
    ];
    for (package, releases) in groups {
        for pair in releases.windows(2) {
            let [older, newer] = pair else { unreachable!() };
            assert_eq!(
                compare_versions(older, newer),
                Less,
                "{package}: {older} and {newer}"
            );
            assert_eq!(
                compare_versions(newer, older),
                Greater,
                "{package}: {newer} and {older}"
            );
        }
    }
}

#[test]
fn compares_packaging_syntax() {
    let versions: &[(&str, &str, Ordering)] = &[
        ("1.24.4_1", "1.24.4_2", Less),
        ("1.24.4", "1.24.4_0", Equal),
        ("1.24.4_10", "1.24.4_2", Greater),
        ("1.24.4_9", "1.24.5", Less),
        ("3.12.0-alpha7", "3.12.0-beta1", Less),
        ("3.12.0-beta4", "3.12.0-rc1", Less),
        ("3.12.0-rc1", "3.12.0", Less),
        ("20240101", "20240201", Less),
        ("1.2.3,123456", "1.2.3,123457", Less),
        ("1.2.3,123456", "1.2.4,123456", Less),
    ];
    for &(left, right, expected) in versions {
        assert_eq!(
            compare_versions(left, right),
            expected,
            "{left} and {right}"
        );
    }
}
