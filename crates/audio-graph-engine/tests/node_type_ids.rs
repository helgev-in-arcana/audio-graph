use std::collections::{BTreeMap, BTreeSet};

use audio_graph_engine::{Plugin, builtin_node_types};

/// Creatable node types exactly match the active identities in the permanent ledger.
#[test]
fn compiled_node_identities_match_the_ledger() {
    let mut ledger = BTreeMap::new();
    for line in include_str!("../../../compatibility/node-type-ids.csv")
        .lines()
        .skip(1)
    {
        let (event, id) = line.split_once(',').unwrap();
        match event {
            "register" => assert!(ledger.insert(id.to_owned(), true).is_none()),
            "retire" => {
                let active = ledger.get_mut(id).expect("retirement follows registration");
                assert!(*active);
                *active = false;
            }
            _ => panic!("invalid ledger event"),
        }
    }
    let mut all = BTreeSet::new();
    let mut creatable = BTreeSet::new();
    for node in builtin_node_types() {
        let id = node.type_uuid.to_string();
        assert!(
            all.insert(id.clone()),
            "duplicate type identity: {}",
            node.name
        );
        assert!(ledger.contains_key(&id), "unregistered type: {}", node.name);
        if node.creatable {
            creatable.insert(id);
        }
    }
    assert!(all.insert(Plugin::TYPE_ID.to_string()));
    creatable.insert(Plugin::TYPE_ID.to_string());
    let active: BTreeSet<_> = ledger
        .into_iter()
        .filter_map(|(id, active)| active.then_some(id))
        .collect();
    assert_eq!(creatable, active);
}
