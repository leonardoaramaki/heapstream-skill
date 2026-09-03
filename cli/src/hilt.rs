//! Live Dagger/Hilt component-graph reconstruction from the heap (port of
//! core/lib.py's hilt helpers + the hilt-tree command).
//!
//! Conventions Hilt's annotation processor emits (verified across Hilt ≥2.40):
//!   Component impls:  Dagger<App>_HiltComponents_SingletonC$<Scope>CImpl
//!   Wrappers:         dagger.internal.DoubleCheck (@Singleton),
//!                     dagger.internal.SingleCheck (@Reusable),
//!                     DelegateFactory / MapFactory / SetFactory (raw)
//!   Dispatch:         one nested SwitchingProvider per component with
//!                     {id: int, <component ref>} — id selects the @Provides
//!                     case in the generated get() switch.
//!   Sentinel:         DoubleCheck/SingleCheck initialise `instance` to a
//!                     shared java.lang.Object UNINITIALIZED marker: a
//!                     non-null instance whose class is literally
//!                     java.lang.Object is unresolved, not resolved.

use crate::agent::AgentConnection;
use crate::commands::with_conn;
use crate::render::c;
use anyhow::Result;
use std::collections::HashMap;

/// Hilt's well-known scope names, in dependency order (parent → child).
const HILT_SCOPES: [&str; 8] = [
    "SingletonC",
    "ActivityRetainedC",
    "ActivityC",
    "ViewModelC",
    "FragmentC",
    "ViewC",
    "ViewWithFragmentC",
    "ServiceC",
];

const RESOLVABLE_WRAPPERS: [&str; 2] =
    ["dagger.internal.DoubleCheck", "dagger.internal.SingleCheck"];

#[derive(Debug)]
struct ProviderInfo {
    field_name: String,
    wrapper_class: String,
    state: &'static str, // "resolved" | "unresolved" | "raw"
    instance_class: Option<String>,
    switch_id: Option<i64>,
}

fn short(fqcn: &str) -> &str {
    fqcn.rsplit('.').next().unwrap_or(fqcn)
}

fn shortest(fqcn: &str) -> &str {
    short(fqcn).rsplit('$').next().unwrap_or(fqcn)
}

/// Discover loaded Hilt component-impl FQCNs, keyed by scope. Match is
/// structural: any class ending in `$<Scope>Impl` containing `_HiltComponents_`.
fn find_components(
    conn: &mut AgentConnection,
    prefix: Option<&str>,
) -> Result<HashMap<&'static str, Vec<String>>> {
    let mut out: HashMap<&'static str, Vec<String>> =
        HILT_SCOPES.iter().map(|s| (*s, Vec::new())).collect();
    for fqcn in conn.list_classes(prefix)? {
        if !fqcn.contains("_HiltComponents_") {
            continue;
        }
        let tail = fqcn.rsplit('$').next().unwrap_or("");
        let Some(scope) = tail.strip_suffix("Impl") else {
            continue;
        };
        if let Some(key) = HILT_SCOPES.iter().find(|s| **s == scope) {
            out.get_mut(key).unwrap().push(fqcn);
        }
    }
    Ok(out)
}

fn switching_provider_id(conn: &mut AgentConnection, tag: u64) -> Option<i64> {
    conn.fields(tag)
        .ok()?
        .iter()
        .find(|f| f.name == "id")
        .and_then(|f| f.value.parse().ok())
}

/// Decode one Provider<T> field. Tolerates partial reads: anything that
/// fails degrades to a 'raw'-state row with whatever was readable.
fn read_provider(conn: &mut AgentConnection, field_name: &str, ptag: u64) -> ProviderInfo {
    let Ok(wrapper_class) = conn.class_of(ptag) else {
        return ProviderInfo {
            field_name: field_name.into(),
            wrapper_class: "<unreadable>".into(),
            state: "raw",
            instance_class: None,
            switch_id: None,
        };
    };

    if RESOLVABLE_WRAPPERS.contains(&wrapper_class.as_str()) {
        let fields = conn.fields(ptag).unwrap_or_default();
        let get = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name)
                .and_then(|f| f.ref_tag)
        };

        if let Some(inst_tag) = get("instance") {
            if let Ok(inst_class) = conn.class_of(inst_tag) {
                // The UNINITIALIZED sentinel masquerades as a non-null Object.
                if inst_class != "java.lang.Object" {
                    return ProviderInfo {
                        field_name: field_name.into(),
                        wrapper_class,
                        state: "resolved",
                        instance_class: Some(inst_class),
                        switch_id: None,
                    };
                }
            }
        }
        let switch_id = get("provider").and_then(|prov_tag| {
            let prov_class = conn.class_of(prov_tag).ok()?;
            prov_class
                .ends_with("$SwitchingProvider")
                .then(|| switching_provider_id(conn, prov_tag))
                .flatten()
        });
        return ProviderInfo {
            field_name: field_name.into(),
            wrapper_class,
            state: "unresolved",
            instance_class: None,
            switch_id,
        };
    }

    // Raw / non-caching provider: SwitchingProvider, DelegateFactory, ...
    let switch_id = wrapper_class
        .ends_with("$SwitchingProvider")
        .then(|| switching_provider_id(conn, ptag))
        .flatten();
    ProviderInfo {
        field_name: field_name.into(),
        wrapper_class,
        state: "raw",
        instance_class: None,
        switch_id,
    }
}

/// Walk one component-impl instance → (modules, bindings). A field is a
/// module when its declared type is non-Provider and contains 'Module'.
fn walk_component(
    conn: &mut AgentConnection,
    component_tag: u64,
) -> (Vec<(String, String)>, Vec<ProviderInfo>) {
    let mut modules = Vec::new();
    let mut bindings = Vec::new();
    let fields = conn.fields(component_tag).unwrap_or_default();
    for f in fields {
        if f.name.starts_with("shadow$_") || f.ref_tag == Some(component_tag) {
            continue;
        }
        if f.typ == "dagger.internal.Provider" {
            if let Some(rt) = f.ref_tag {
                bindings.push(read_provider(conn, &f.name, rt));
            }
        } else if f.typ.contains("Module") && f.ref_tag.is_some() {
            modules.push((f.name, f.typ));
        }
    }
    (modules, bindings)
}

/// Climb the retainer graph from a component-impl to its real-world owner
/// (Activity/Fragment/Service), skipping Hilt/dagger/stdlib transit nodes.
fn find_scope_owner(conn: &mut AgentConnection, component_tag: u64) -> Option<(u64, String)> {
    const MAX_HOPS: usize = 4;
    const RETAINER_LIMIT: u64 = 32;
    let mut frontier = vec![component_tag];
    let mut seen: std::collections::HashSet<u64> = frontier.iter().copied().collect();
    for _ in 0..MAX_HOPS {
        let mut next = Vec::new();
        for tag in &frontier {
            let Ok((rows, _)) = conn.retainers(*tag, RETAINER_LIMIT) else {
                continue;
            };
            for r in rows {
                if r.is_root() || r.referrer_tag == 0 || !seen.insert(r.referrer_tag) {
                    continue;
                }
                let Ok(cls) = conn.class_of(r.referrer_tag) else {
                    continue;
                };
                let transit = cls.contains("_HiltComponents_")
                    || cls.starts_with("dagger.internal.")
                    || cls.starts_with("dagger.hilt.")
                    || cls.starts_with("java.util.")
                    || cls.starts_with("java.lang.ref.")
                    || cls.starts_with("androidx.lifecycle.ViewModel");
                if transit {
                    next.push(r.referrer_tag);
                } else {
                    return Some((r.referrer_tag, cls));
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    None
}

pub fn cmd_hilt_tree(
    package: &str,
    port: u16,
    prefix: Option<&str>,
    top: usize,
    max_instances: u64,
) -> Result<()> {
    let prefix = prefix.map(str::to_string);
    with_conn(package, port, move |conn| {
        let by_scope = find_components(conn, prefix.as_deref())?;
        if by_scope.values().all(Vec::is_empty) {
            let scoped = prefix
                .as_deref()
                .map(|p| format!(" under prefix {p}"))
                .unwrap_or_default();
            println!(
                "{}No Hilt component-impl classes found{scoped}.{}",
                c::YELLOW,
                c::RESET
            );
            println!(
                "{}Tip: pass --prefix <your.app.package> to bound the class scan.{}",
                c::DIM,
                c::RESET
            );
            return Ok(());
        }

        for scope in HILT_SCOPES {
            for fqcn in &by_scope[scope] {
                let (instances, total, _) = conn.instances(fqcn, max_instances)?;
                if total == 0 {
                    println!(
                        "\n{}[ {scope}: 0 live instances ]  ({}){}",
                        c::DIM,
                        short(fqcn),
                        c::RESET
                    );
                    continue;
                }
                for (idx, (tag, _size)) in instances.iter().enumerate() {
                    let suffix = if total > 1 {
                        format!(" #{}/{}", idx + 1, total)
                    } else {
                        String::new()
                    };
                    println!("\n{}{}{}", c::BOLD, "=".repeat(78), c::RESET);
                    println!("{}  {scope}{suffix} — tag {tag}{}", c::BOLD, c::RESET);
                    println!("{}{}{}", c::BOLD, "=".repeat(78), c::RESET);
                    println!("  {}{fqcn}{}", c::DIM, c::RESET);

                    // Real-world owner for non-singleton scopes — singletons
                    // are app-rooted, so skip.
                    if scope != "SingletonC" {
                        if let Some((owner_tag, owner_cls)) = find_scope_owner(conn, *tag) {
                            println!(
                                "  owner: {}{}{} {}(tag={owner_tag}) [{owner_cls}]{}",
                                c::GREEN,
                                short(&owner_cls),
                                c::RESET,
                                c::DIM,
                                c::RESET
                            );
                        }
                    }

                    let (modules, bindings) = walk_component(conn, *tag);
                    if !modules.is_empty() {
                        println!("\n  {}Modules ({}):{}", c::BOLD, modules.len(), c::RESET);
                        let name_w = modules.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
                        let mut sorted = modules.clone();
                        sorted.sort();
                        for (fname, fqcn_mod) in &sorted {
                            let pkg: String = fqcn_mod
                                .rsplit_once('.')
                                .map(|(p, _)| p.to_string())
                                .unwrap_or_default();
                            println!(
                                "    • {fname:<name_w$}  {}   {}[{pkg}]{}",
                                short(fqcn_mod),
                                c::DIM,
                                c::RESET
                            );
                        }
                    }
                    if bindings.is_empty() {
                        continue;
                    }

                    let mut wrapper_counts: HashMap<String, usize> = HashMap::new();
                    let (mut resolved, mut unresolved, mut raw) =
                        (Vec::new(), Vec::new(), Vec::new());
                    for b in bindings {
                        *wrapper_counts
                            .entry(shortest(&b.wrapper_class).to_string())
                            .or_default() += 1;
                        match b.state {
                            "resolved" => resolved.push(b),
                            "unresolved" => unresolved.push(b),
                            _ => raw.push(b),
                        }
                    }
                    let total_bindings = resolved.len() + unresolved.len() + raw.len();
                    println!(
                        "\n  {}Bindings: {total_bindings} total{}",
                        c::BOLD,
                        c::RESET
                    );
                    println!("  Wrapper distribution:");
                    let mut counts: Vec<_> = wrapper_counts.into_iter().collect();
                    counts.sort_by(|a, b| b.1.cmp(&a.1));
                    for (k, v) in counts {
                        println!("    {v:>4}  {k}");
                    }

                    let print_group =
                        |title: String,
                         mut rows: Vec<ProviderInfo>,
                         render: &dyn Fn(&ProviderInfo) -> String| {
                            if rows.is_empty() {
                                return;
                            }
                            println!("\n  {title}: {}", rows.len());
                            rows.sort_by(|a, b| a.field_name.cmp(&b.field_name));
                            for b in rows.iter().take(top) {
                                println!("{}", render(b));
                            }
                            if rows.len() > top {
                                println!("    {}… +{} more{}", c::DIM, rows.len() - top, c::RESET);
                            }
                        };

                    print_group(
                        format!("{}Resolved{} (instance built)", c::GREEN, c::RESET),
                        resolved,
                        &|b| {
                            format!(
                                "    [{:<11}] {:<48} → {}",
                                short(&b.wrapper_class),
                                b.field_name,
                                b.instance_class.as_deref().map(short).unwrap_or("?")
                            )
                        },
                    );
                    print_group(
                        format!(
                            "{}Unresolved{} (wrapped, get() not called)",
                            c::YELLOW,
                            c::RESET
                        ),
                        unresolved,
                        &|b| {
                            let id = b
                                .switch_id
                                .map(|i| i.to_string())
                                .unwrap_or_else(|| "?".into());
                            format!(
                                "    [{:<11}] {:<48} {}(switch id={id}){}",
                                short(&b.wrapper_class),
                                b.field_name,
                                c::DIM,
                                c::RESET
                            )
                        },
                    );
                    print_group(
                        format!(
                            "{}Raw{} (no DoubleCheck/SingleCheck wrap)",
                            c::CYAN,
                            c::RESET
                        ),
                        raw,
                        &|b| {
                            let id = b
                                .switch_id
                                .map(|i| format!(" {}(switch id={i}){}", c::DIM, c::RESET))
                                .unwrap_or_default();
                            format!(
                                "    [{:<18}] {:<48}{id}",
                                shortest(&b.wrapper_class),
                                b.field_name
                            )
                        },
                    );
                }
            }
        }
        Ok(())
    })
}
