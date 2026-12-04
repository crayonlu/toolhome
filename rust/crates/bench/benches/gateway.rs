//! Criterion micro-benchmarks for the hot pure functions. Numbers here are
//! stable across machines; end-to-end numbers come from `bench-gateway`.

use criterion::{Criterion, criterion_group, criterion_main};
use std::collections::BTreeMap;
use toolhome_core::models::{ProjectionEntry, ProjectionIndex, Visibility};
use toolhome_core::naming::aggregate_tool_name;
use toolhome_core::stable_json::canonicalize;

fn bench_names(criterion: &mut Criterion) {
    criterion.bench_function("aggregate_tool_name/680", |bench| {
        bench.iter(|| {
            for index in 0..680 {
                let _ = aggregate_tool_name("github", &format!("search_code_{index}"));
            }
        });
    });
}

fn bench_canonicalize(criterion: &mut Criterion) {
    let tools: Vec<serde_json::Value> = (0..680)
        .map(|index| {
            serde_json::json!({
                "name": format!("tool_{index}"),
                "description": "A realistic description used by a real catalog",
                "inputSchema": {"type": "object", "properties": {
                    "id": {"type": "string"},
                    "limit": {"type": "integer", "default": 20}
                }, "required": ["id"]}
            })
        })
        .collect();
    let value = serde_json::Value::Array(tools);
    criterion.bench_function("canonicalize/680-tools", |bench| {
        bench.iter(|| canonicalize(&value));
    });
}

fn bench_projection_lookup(criterion: &mut Criterion) {
    let mut index = ProjectionIndex::default();
    for server in 0..17 {
        let mut entry = ProjectionEntry::default();
        entry.default_visibility = Some(Visibility::Visible);
        entry
            .overrides
            .insert(format!("tool_{server}"), Visibility::Hidden);
        index.insert(format!("server-{server}"), entry);
    }
    criterion.bench_function("projection/is_visible", |bench| {
        let mut counter = 0usize;
        bench.iter(|| {
            let server = format!("server-{}", counter % 17);
            counter += 1;
            index.is_visible(&server, "tool_0")
        });
    });
    let _ = BTreeMap::<String, String>::new();
}

criterion_group!(
    benches,
    bench_names,
    bench_canonicalize,
    bench_projection_lookup
);
criterion_main!(benches);
