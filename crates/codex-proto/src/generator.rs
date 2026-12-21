//! Rust source generator for the Codex app-server schema bundle (R3 §4.2).
//!
//! Input: `codex_app_server_protocol.schemas.json` from `codex app-server generate-json-schema
//! --experimental` (definitions at the top level for the v1 request/notification wrappers and
//! under `definitions.v2` for the v2 API). Output: one Rust module with
//!
//! - method tables for every client request, server notification and server request (with the
//!   params type name), used by the drift check and for method-name constants;
//! - serde types for the transitive closure of [`ROOTS`] — what tandem's driver reads or writes.
//!
//! Decoding is tolerant by construction, because Codex ships weekly (R3 §2.4):
//! - every struct keeps unknown fields in `rest` (`#[serde(flatten)]`), so nothing is lost on
//!   re-encode;
//! - optional fields are `Option<T>`; required fields default when missing or `null`;
//! - string enums carry `Unknown(String)`; tagged unions carry `Unknown(Value)`, which also
//!   catches a known tag whose body no longer decodes;
//! - shapes the generator does not model (mixed unions, inline objects) are `serde_json::Value`.
//!
//! The generator is deterministic; `tests/generated.rs` checks the committed output matches.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use serde_json::{Map, Value};

/// Client requests whose params (and `*Response`, when present) the driver uses.
pub const ROOT_REQUESTS: &[&str] = &[
    "initialize",
    "thread/start",
    "thread/resume",
    "thread/fork",
    "thread/unarchive",
    "thread/unsubscribe",
    "thread/read",
    "thread/name/set",
    "turn/start",
    "turn/steer",
    "turn/interrupt",
    "model/list",
    "account/read",
    "account/rateLimits/read",
    "config/read",
    "skills/list",
];

/// Server notifications the driver handles.
pub const ROOT_NOTIFICATIONS: &[&str] = &[
    "error",
    "thread/started",
    "thread/status/changed",
    "thread/archived",
    "thread/closed",
    "thread/name/updated",
    "thread/tokenUsage/updated",
    "thread/compacted",
    "turn/started",
    "turn/completed",
    "turn/plan/updated",
    "item/started",
    "item/completed",
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/summaryPartAdded",
    "item/reasoning/textDelta",
    "item/commandExecution/outputDelta",
    "item/fileChange/outputDelta",
    "item/mcpToolCall/progress",
    "serverRequest/resolved",
    "mcpServer/startupStatus/updated",
    "account/updated",
    "account/rateLimits/updated",
    "account/login/completed",
    "model/rerouted",
    "warning",
    "deprecationNotice",
    "configWarning",
];

/// Extra named types to generate even if no root reaches them.
pub const ROOT_TYPES: &[&str] = &["Model", "RateLimitSnapshot", "ThreadItem", "UserInput"];

/// One row of a method table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodRow {
    pub method: String,
    pub params: Option<String>,
}

/// Method tables read from a schema bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Methods {
    pub client_requests: Vec<MethodRow>,
    pub client_notifications: Vec<MethodRow>,
    pub server_requests: Vec<MethodRow>,
    pub server_notifications: Vec<MethodRow>,
}

/// Reads the four method tables (`ClientRequest`, `ClientNotification`, `ServerRequest`,
/// `ServerNotification`).
pub fn methods(bundle: &Value) -> Result<Methods, String> {
    let defs = definitions(bundle)?;
    let table = |name: &str| -> Result<Vec<MethodRow>, String> {
        let def = defs
            .get(name)
            .ok_or_else(|| format!("schema has no {name}"))?;
        let variants = def
            .get("oneOf")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{name} is not a oneOf"))?;
        let mut rows = Vec::new();
        for v in variants {
            let props = v.get("properties");
            let method = props
                .and_then(|p| p.get("method"))
                .and_then(|m| m.get("enum"))
                .and_then(|e| e.get(0))
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{name}: variant without a method"))?;
            let params = props
                .and_then(|p| p.get("params"))
                .and_then(|p| p.get("$ref"))
                .and_then(Value::as_str)
                .map(|r| r.rsplit('/').next().unwrap_or(r).to_string());
            rows.push(MethodRow {
                method: method.to_string(),
                params,
            });
        }
        Ok(rows)
    };
    Ok(Methods {
        client_requests: table("ClientRequest")?,
        client_notifications: table("ClientNotification")?,
        server_requests: table("ServerRequest")?,
        server_notifications: table("ServerNotification")?,
    })
}

fn definitions(bundle: &Value) -> Result<&Map<String, Value>, String> {
    bundle
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_else(|| "schema bundle has no definitions".to_string())
}

/// Generates the module source for `bundle`, labelled with the Codex `version` it came from.
pub fn generate(bundle: &Value, version: &str) -> Result<String, String> {
    let defs = definitions(bundle)?;
    let methods = methods(bundle)?;
    let mut g = Gen {
        defs,
        queue: Vec::new(),
        seen: BTreeSet::new(),
        items: BTreeMap::new(),
        edges: BTreeMap::new(),
    };
    let lookup_params = |rows: &[MethodRow], m: &str| -> Result<Option<String>, String> {
        rows.iter()
            .find(|r| r.method == m)
            .map(|r| r.params.clone())
            .ok_or_else(|| format!("schema has no method {m}"))
    };
    for m in ROOT_REQUESTS {
        if let Some(p) = lookup_params(&methods.client_requests, m)? {
            if let Some(resp) = p.strip_suffix("Params").map(|s| format!("{s}Response"))
                && g.find(&resp).is_some()
            {
                g.want(&resp);
            }
            g.want(&p);
        }
    }
    for m in ROOT_NOTIFICATIONS {
        if let Some(p) = lookup_params(&methods.server_notifications, m)? {
            g.want(&p);
        }
    }
    for row in &methods.server_requests {
        if let Some(p) = &row.params {
            g.want(p);
            if let Some(resp) = p.strip_suffix("Params").map(|s| format!("{s}Response"))
                && g.find(&resp).is_some()
            {
                g.want(&resp);
            }
        }
    }
    for t in ROOT_TYPES {
        g.want(t);
    }
    while let Some(name) = g.queue.pop() {
        g.emit_named(&name)?;
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// @generated by `cargo run -p codex-proto --bin codex-proto-gen` from Codex {version}'s\n\
         // `codex app-server generate-json-schema --experimental`. Do not edit.\n"
    );
    let _ = writeln!(out, "use std::collections::BTreeMap;\n");
    let _ = writeln!(
        out,
        "use serde::{{Deserialize, Deserializer, Serialize, Serializer}};"
    );
    let _ = writeln!(out, "use serde_json::{{Map, Value}};\n");
    let _ = writeln!(out, "/// Codex version this module was generated from.");
    let _ = writeln!(out, "pub const SCHEMA_VERSION: &str = {version:?};\n");
    write_table(&mut out, "CLIENT_REQUESTS", &methods.client_requests);
    write_table(
        &mut out,
        "CLIENT_NOTIFICATIONS",
        &methods.client_notifications,
    );
    write_table(&mut out, "SERVER_REQUESTS", &methods.server_requests);
    write_table(
        &mut out,
        "SERVER_NOTIFICATIONS",
        &methods.server_notifications,
    );
    write_method_consts(&mut out, &methods);

    // Box direct references that close a cycle, so every type has a finite size.
    let boxed = g.boxed_edges();
    for (name, item) in &g.items {
        let code = match item {
            Item::Code(c) => c.clone(),
            Item::Struct(s) => s.render(name, &boxed),
            Item::Tagged(t) => t.render(name, &boxed),
        };
        out.push_str(&code);
        out.push('\n');
    }
    Ok(out)
}

fn write_table(out: &mut String, name: &str, rows: &[MethodRow]) {
    let _ = writeln!(
        out,
        "/// `(method, params type)` for every entry of the schema's union."
    );
    let _ = writeln!(out, "pub const {name}: &[(&str, Option<&str>)] = &[");
    for r in rows {
        match &r.params {
            Some(p) => {
                let _ = writeln!(out, "    ({:?}, Some({p:?})),", r.method);
            }
            None => {
                let _ = writeln!(out, "    ({:?}, None),", r.method);
            }
        }
    }
    let _ = writeln!(out, "];\n");
}

fn write_method_consts(out: &mut String, m: &Methods) {
    let mut seen = BTreeSet::new();
    let _ = writeln!(out, "/// Method names as constants.");
    let _ = writeln!(out, "pub mod method {{");
    for r in m
        .client_requests
        .iter()
        .chain(&m.client_notifications)
        .chain(&m.server_requests)
        .chain(&m.server_notifications)
    {
        let mut c = screaming(&r.method);
        if !seen.insert(c.clone()) {
            // Same constant name from a different spelling: keep both, distinctly.
            let mut n = 2;
            while !seen.insert(format!("{c}_{n}")) {
                n += 1;
            }
            c = format!("{c}_{n}");
        }
        let _ = writeln!(out, "    pub const {c}: &str = {:?};", r.method);
    }
    let _ = writeln!(out, "}}\n");
}

enum Item {
    Code(String),
    Struct(StructDef),
    Tagged(TaggedDef),
}

struct Field {
    json: String,
    rust: String,
    ty: Ty,
    doc: Option<String>,
    /// Required and not nullable: plain `T`, defaulted when missing or null.
    plain: bool,
    /// Required but nullable: `Option<T>` that serializes `null`.
    required_nullable: bool,
}

struct StructDef {
    doc: Option<String>,
    fields: Vec<Field>,
    rest: String,
    /// Tag key to drop from `rest` when this struct is a tagged-union variant.
    tag: Option<String>,
}

struct Variant {
    tag_value: String,
    rust: String,
    ty: String,
}

struct TaggedDef {
    doc: Option<String>,
    tag: String,
    variants: Vec<Variant>,
}

/// A Rust type expression plus the named types it references directly (not through a
/// collection), for cycle boxing.
#[derive(Clone)]
struct Ty {
    expr: TyExpr,
}

#[derive(Clone)]
enum TyExpr {
    Raw(&'static str),
    Named(String),
    Vec(Box<TyExpr>),
    Map(Box<TyExpr>),
}

impl TyExpr {
    fn render(&self, boxed_targets: &BTreeSet<String>) -> String {
        match self {
            Self::Raw(s) => (*s).to_string(),
            Self::Named(n) if boxed_targets.contains(n) => format!("Box<{n}>"),
            Self::Named(n) => n.clone(),
            // Collections are heap-allocated already.
            Self::Vec(t) => format!("Vec<{}>", t.render(&BTreeSet::new())),
            Self::Map(t) => format!("BTreeMap<String, {}>", t.render(&BTreeSet::new())),
        }
    }

    fn direct(&self) -> Option<&str> {
        match self {
            Self::Named(n) => Some(n),
            _ => None,
        }
    }
}

struct Gen<'a> {
    defs: &'a Map<String, Value>,
    queue: Vec<String>,
    seen: BTreeSet<String>,
    items: BTreeMap<String, Item>,
    /// Direct (non-collection) references between generated types.
    edges: BTreeMap<String, BTreeSet<String>>,
}

impl<'a> Gen<'a> {
    fn find(&self, name: &str) -> Option<&'a Value> {
        self.defs
            .get("v2")
            .and_then(|v| v.get(name))
            .or_else(|| self.defs.get(name))
    }

    fn want(&mut self, name: &str) {
        if name == "RequestId" {
            return;
        }
        if self.seen.insert(name.to_string()) {
            self.queue.push(name.to_string());
        }
    }

    fn resolve_ref(&mut self, r: &str) -> TyExpr {
        let name = r.rsplit('/').next().unwrap_or(r).to_string();
        if name == "RequestId" {
            return TyExpr::Raw("crate::RequestId");
        }
        self.want(&name);
        TyExpr::Named(name)
    }

    fn emit_named(&mut self, name: &str) -> Result<(), String> {
        let schema = self
            .find(name)
            .ok_or_else(|| format!("no definition {name}"))?;
        let item = self.item_for(name, schema)?;
        self.items.insert(name.to_string(), item);
        Ok(())
    }

    fn item_for(&mut self, name: &str, s: &'a Value) -> Result<Item, String> {
        let doc = doc_of(s);
        // Common properties beside a discriminated union (e.g. `ThreadItem`'s lifecycle
        // times): a tagged enum whose variants each carry the common fields.
        if let (Some(common), Some(members)) = (
            s.get("properties").and_then(Value::as_object),
            s.get("oneOf").and_then(Value::as_array),
        ) && let Some(tag) = discriminator(members)
        {
            let merged: Vec<Value> = members
                .iter()
                .map(|m| {
                    let mut m = m.clone();
                    if let Some(p) = m.get_mut("properties").and_then(Value::as_object_mut) {
                        for (k, v) in common {
                            p.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                    m
                })
                .collect();
            return Ok(Item::Tagged(self.tagged_def(name, doc, &tag, &merged)));
        }
        if s.get("properties").is_some_and(Value::is_object) {
            let def = self.struct_def(name, s, None);
            return Ok(Item::Struct(def));
        }
        if let Some(values) = string_enum_values(s) {
            return Ok(Item::Code(render_string_enum(
                name,
                doc.as_deref(),
                &values,
            )));
        }
        let union = s
            .get("oneOf")
            .or_else(|| s.get("anyOf"))
            .and_then(Value::as_array);
        if let Some(members) = union {
            // A union of string enums is one string enum.
            let mut all = Vec::new();
            let mut all_strings = true;
            for m in members {
                match string_enum_values(m) {
                    Some(v) => all.extend(v),
                    None => all_strings = false,
                }
            }
            if all_strings && !all.is_empty() {
                return Ok(Item::Code(render_string_enum(name, doc.as_deref(), &all)));
            }
            if let Some(tag) = discriminator(members) {
                return Ok(Item::Tagged(self.tagged_def(name, doc, &tag, members)));
            }
        }
        if let Some(inner) = s.get("allOf").and_then(Value::as_array)
            && inner.len() == 1
        {
            let ty = self.ty(&inner[0]).0;
            return Ok(Item::Code(alias(name, doc.as_deref(), &ty.expr)));
        }
        let (ty, _) = self.ty(s);
        Ok(Item::Code(alias(name, doc.as_deref(), &ty.expr)))
    }

    fn struct_def(&mut self, name: &str, s: &Value, tag: Option<&str>) -> StructDef {
        let props: Option<&Map<String, Value>> = s.get("properties").and_then(Value::as_object);
        let required: BTreeSet<&str> = s
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut fields = Vec::new();
        let mut used = BTreeSet::new();
        // Sorted, not map order: serde_json's `preserve_order` is feature-unified in from other
        // crates (agent-client-protocol-schema), and the output must not depend on it.
        let mut props: Vec<(&String, &Value)> = props.into_iter().flatten().collect();
        props.sort_by(|a, b| a.0.cmp(b.0));
        for (key, ps) in props {
            if Some(key.as_str()) == tag {
                continue;
            }
            let (ty, nullable) = self.ty(ps);
            let mut rust = field_ident(key);
            while !used.insert(rust.clone()) {
                rust.push('_');
            }
            if let Some(d) = ty.expr.direct() {
                self.edges
                    .entry(name.to_string())
                    .or_default()
                    .insert(d.to_string());
            }
            let req = required.contains(key.as_str());
            fields.push(Field {
                json: key.clone(),
                rust,
                ty,
                doc: doc_of(ps),
                plain: req && !nullable,
                required_nullable: req && nullable,
            });
        }
        let mut rest = "rest".to_string();
        while used.contains(&rest) {
            rest.push('_');
        }
        StructDef {
            doc: doc_of(s),
            fields,
            rest,
            tag: tag.map(str::to_owned),
        }
    }

    fn tagged_def(
        &mut self,
        name: &str,
        doc: Option<String>,
        tag: &str,
        members: &[Value],
    ) -> TaggedDef {
        let mut variants = Vec::new();
        let mut used = BTreeSet::new();
        for m in members {
            let tag_value = tag_value(m, tag).unwrap_or_default();
            let mut rust = pascal(&tag_value);
            if rust.is_empty() || rust == "Unknown" {
                rust = format!("V{rust}");
            }
            while !used.insert(rust.clone()) {
                rust.push('_');
            }
            let mut ty = m
                .get("title")
                .and_then(Value::as_str)
                .map(pascal)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| format!("{name}{rust}"));
            if self.find(&ty).is_some() || self.items.contains_key(&ty) || self.seen.contains(&ty) {
                ty = format!("{name}{rust}");
            }
            self.seen.insert(ty.clone());
            let def = self.struct_def(&ty, m, Some(tag));
            self.items.insert(ty.clone(), Item::Struct(def));
            self.edges
                .entry(name.to_string())
                .or_default()
                .insert(ty.clone());
            variants.push(Variant {
                tag_value,
                rust,
                ty,
            });
        }
        TaggedDef {
            doc,
            tag: tag.to_string(),
            variants,
        }
    }

    /// Type of a property schema, and whether `null` is allowed.
    fn ty(&mut self, s: &Value) -> (Ty, bool) {
        let raw = |r| Ty {
            expr: TyExpr::Raw(r),
        };
        match s {
            Value::Bool(_) => return (raw("Value"), true),
            Value::Object(_) => {}
            _ => return (raw("Value"), true),
        }
        if let Some(r) = s.get("$ref").and_then(Value::as_str) {
            return (
                Ty {
                    expr: self.resolve_ref(r),
                },
                false,
            );
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(members) = s.get(key).and_then(Value::as_array) {
                let non_null: Vec<&Value> = members.iter().filter(|m| !is_null(m)).collect();
                let nullable = non_null.len() < members.len();
                if non_null.len() == 1 && s.get("properties").is_none() {
                    let (t, n) = self.ty(non_null[0]);
                    return (t, n || nullable);
                }
                return (raw("Value"), true);
            }
        }
        if let Some(inner) = s.get("allOf").and_then(Value::as_array) {
            if inner.len() == 1 {
                return self.ty(&inner[0]);
            }
            return (raw("Value"), true);
        }
        let (types, nullable): (Vec<&str>, bool) = match s.get("type") {
            Some(Value::String(t)) => (vec![t.as_str()], false),
            Some(Value::Array(ts)) => {
                let all: Vec<&str> = ts.iter().filter_map(Value::as_str).collect();
                let nullable = all.contains(&"null");
                (all.into_iter().filter(|t| *t != "null").collect(), nullable)
            }
            _ => (vec![], true),
        };
        if types.len() != 1 {
            return (raw("Value"), true);
        }
        let expr = match types[0] {
            "string" => TyExpr::Raw("String"),
            "integer" => TyExpr::Raw("i64"),
            "number" => TyExpr::Raw("f64"),
            "boolean" => TyExpr::Raw("bool"),
            "array" => {
                let item = match s.get("items") {
                    Some(i) if !i.is_array() => self.ty(i).0.expr,
                    _ => TyExpr::Raw("Value"),
                };
                TyExpr::Vec(Box::new(item))
            }
            "object" => {
                if s.get("properties").is_some() {
                    TyExpr::Raw("Value")
                } else {
                    match s.get("additionalProperties") {
                        Some(ap)
                            if ap.is_object() && !ap.as_object().is_some_and(Map::is_empty) =>
                        {
                            TyExpr::Map(Box::new(self.ty(ap).0.expr))
                        }
                        _ => TyExpr::Raw("Map<String, Value>"),
                    }
                }
            }
            _ => TyExpr::Raw("Value"),
        };
        (Ty { expr }, nullable)
    }

    /// `(from, to)` direct references that must be boxed: `to` can reach back to `from`.
    fn boxed_edges(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (from, tos) in &self.edges {
            for to in tos {
                if self.reaches(to, from) {
                    out.entry(from.clone()).or_default().insert(to.clone());
                }
            }
        }
        out
    }

    fn reaches(&self, from: &str, target: &str) -> bool {
        let mut stack = vec![from.to_string()];
        let mut seen = BTreeSet::new();
        while let Some(n) = stack.pop() {
            if n == target {
                return true;
            }
            if !seen.insert(n.clone()) {
                continue;
            }
            if let Some(next) = self.edges.get(&n) {
                stack.extend(next.iter().cloned());
            }
        }
        false
    }
}

impl StructDef {
    fn render(&self, name: &str, boxed: &BTreeMap<String, BTreeSet<String>>) -> String {
        let empty = BTreeSet::new();
        let targets = boxed.get(name).unwrap_or(&empty);
        let mut o = String::new();
        if let Some(d) = &self.doc {
            let _ = writeln!(o, "#[doc = {d:?}]");
        }
        let _ = writeln!(
            o,
            "#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]"
        );
        let _ = writeln!(o, "pub struct {name} {{");
        for f in &self.fields {
            if let Some(d) = &f.doc {
                let _ = writeln!(o, "    #[doc = {d:?}]");
            }
            let ty = f.ty.expr.render(targets);
            if f.plain {
                let _ = writeln!(
                    o,
                    "    #[serde(rename = {:?}, default, deserialize_with = \"crate::de::null_as_default\")]",
                    f.json
                );
                let _ = writeln!(o, "    pub {}: {ty},", f.rust);
            } else if f.required_nullable {
                let _ = writeln!(o, "    #[serde(rename = {:?}, default)]", f.json);
                let _ = writeln!(o, "    pub {}: Option<{ty}>,", f.rust);
            } else {
                let _ = writeln!(
                    o,
                    "    #[serde(rename = {:?}, default, skip_serializing_if = \"Option::is_none\")]",
                    f.json
                );
                let _ = writeln!(o, "    pub {}: Option<{ty}>,", f.rust);
            }
        }
        let _ = writeln!(
            o,
            "    /// Fields this schema version does not know; kept for re-encoding."
        );
        let _ = writeln!(o, "    #[serde(flatten)]");
        let _ = writeln!(o, "    pub {}: Map<String, Value>,", self.rest);
        let _ = writeln!(o, "}}");
        if let Some(tag) = &self.tag {
            let _ = writeln!(o, "\nimpl {name} {{");
            let _ = writeln!(
                o,
                "    fn strip_tag(mut self) -> Self {{\n        self.{}.remove({tag:?});\n        self\n    }}",
                self.rest
            );
            let _ = writeln!(o, "}}");
        }
        o
    }
}

impl TaggedDef {
    fn render(&self, name: &str, boxed: &BTreeMap<String, BTreeSet<String>>) -> String {
        let empty = BTreeSet::new();
        let targets = boxed.get(name).unwrap_or(&empty);
        let mut o = String::new();
        if let Some(d) = &self.doc {
            let _ = writeln!(o, "#[doc = {d:?}]");
        }
        let _ = writeln!(o, "#[derive(Debug, Clone, PartialEq)]");
        let _ = writeln!(o, "pub enum {name} {{");
        for v in &self.variants {
            let ty = TyExpr::Named(v.ty.clone()).render(targets);
            let _ = writeln!(o, "    /// `{}: {:?}`", self.tag, v.tag_value);
            let _ = writeln!(o, "    {}({ty}),", v.rust);
        }
        let _ = writeln!(
            o,
            "    /// A tag this schema version does not know, or a body that no longer decodes."
        );
        let _ = writeln!(o, "    Unknown(Value),");
        let _ = writeln!(o, "}}\n");
        let _ = writeln!(
            o,
            "impl Default for {name} {{\n    fn default() -> Self {{\n        Self::Unknown(Value::Null)\n    }}\n}}\n"
        );
        let _ = writeln!(o, "impl {name} {{");
        let _ = writeln!(o, "    /// The discriminator key.");
        let _ = writeln!(o, "    pub const TAG: &'static str = {:?};\n", self.tag);
        let _ = writeln!(o, "    /// The discriminator value, if any.");
        let _ = writeln!(o, "    pub fn tag(&self) -> Option<&str> {{");
        let _ = writeln!(o, "        match self {{");
        for v in &self.variants {
            let _ = writeln!(
                o,
                "            Self::{}(_) => Some({:?}),",
                v.rust, v.tag_value
            );
        }
        let _ = writeln!(
            o,
            "            Self::Unknown(v) => v.get(Self::TAG).and_then(Value::as_str),"
        );
        let _ = writeln!(o, "        }}\n    }}\n}}\n");
        let _ = writeln!(o, "impl Serialize for {name} {{");
        let _ = writeln!(
            o,
            "    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {{"
        );
        let _ = writeln!(o, "        match self {{");
        for v in &self.variants {
            let _ = writeln!(
                o,
                "            Self::{}(x) => crate::de::serialize_tagged(s, Self::TAG, {:?}, x),",
                v.rust, v.tag_value
            );
        }
        let _ = writeln!(o, "            Self::Unknown(v) => v.serialize(s),");
        let _ = writeln!(o, "        }}\n    }}\n}}\n");
        let _ = writeln!(o, "impl<'de> Deserialize<'de> for {name} {{");
        let _ = writeln!(
            o,
            "    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {{"
        );
        let _ = writeln!(o, "        let v = Value::deserialize(d)?;");
        let _ = writeln!(
            o,
            "        let tag = v.get(Self::TAG).and_then(Value::as_str).map(str::to_owned);"
        );
        let _ = writeln!(o, "        Ok(match tag.as_deref() {{");
        for v in &self.variants {
            let wrap = if targets.contains(&v.ty) {
                "|x| Self::".to_string() + &v.rust + "(Box::new(x.strip_tag()))"
            } else {
                "|x| Self::".to_string() + &v.rust + "(x.strip_tag())"
            };
            let _ = writeln!(
                o,
                "            Some({:?}) => serde_json::from_value::<{}>(v.clone()).map({wrap}).unwrap_or(Self::Unknown(v)),",
                v.tag_value, v.ty
            );
        }
        let _ = writeln!(o, "            _ => Self::Unknown(v),");
        let _ = writeln!(o, "        }})\n    }}\n}}");
        o
    }
}

fn render_string_enum(name: &str, doc: Option<&str>, values: &[String]) -> String {
    let mut variants: Vec<(String, String)> = Vec::new();
    let mut used = BTreeSet::new();
    for v in values {
        if variants.iter().any(|(_, existing)| existing == v) {
            continue;
        }
        let mut rust = pascal(v);
        if rust.is_empty() || rust == "Unknown" || rust.starts_with(|c: char| c.is_ascii_digit()) {
            rust = format!("V{rust}");
        }
        while !used.insert(rust.clone()) {
            rust.push('_');
        }
        variants.push((rust, v.clone()));
    }
    let mut o = String::new();
    if let Some(d) = doc {
        let _ = writeln!(o, "#[doc = {d:?}]");
    }
    let _ = writeln!(o, "#[derive(Debug, Clone, PartialEq, Eq, Hash)]");
    let _ = writeln!(o, "pub enum {name} {{");
    for (rust, v) in &variants {
        let _ = writeln!(o, "    /// `{v:?}`");
        let _ = writeln!(o, "    {rust},");
    }
    let _ = writeln!(o, "    /// A value this schema version does not know.");
    let _ = writeln!(o, "    Unknown(String),");
    let _ = writeln!(o, "}}\n");
    let _ = writeln!(
        o,
        "impl Default for {name} {{\n    fn default() -> Self {{\n        Self::Unknown(String::new())\n    }}\n}}\n"
    );
    let _ = writeln!(o, "impl {name} {{");
    let _ = writeln!(o, "    /// Every known value, in schema order.");
    let _ = writeln!(o, "    pub const KNOWN: &'static [&'static str] = &[");
    for (_, v) in &variants {
        let _ = writeln!(o, "        {v:?},");
    }
    let _ = writeln!(o, "    ];\n");
    let _ = writeln!(o, "    /// The wire spelling.");
    let _ = writeln!(o, "    pub fn as_str(&self) -> &str {{");
    let _ = writeln!(o, "        match self {{");
    for (rust, v) in &variants {
        let _ = writeln!(o, "            Self::{rust} => {v:?},");
    }
    let _ = writeln!(o, "            Self::Unknown(s) => s,");
    let _ = writeln!(o, "        }}\n    }}\n}}\n");
    let _ = writeln!(o, "impl From<&str> for {name} {{");
    let _ = writeln!(o, "    fn from(s: &str) -> Self {{");
    let _ = writeln!(o, "        match s {{");
    for (rust, v) in &variants {
        let _ = writeln!(o, "            {v:?} => Self::{rust},");
    }
    let _ = writeln!(o, "            other => Self::Unknown(other.to_owned()),");
    let _ = writeln!(o, "        }}\n    }}\n}}\n");
    let _ = writeln!(o, "impl Serialize for {name} {{");
    let _ = writeln!(
        o,
        "    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {{\n        s.serialize_str(self.as_str())\n    }}\n}}\n"
    );
    let _ = writeln!(o, "impl<'de> Deserialize<'de> for {name} {{");
    let _ = writeln!(
        o,
        "    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {{\n        Ok(Self::from(crate::de::lenient_string(d)?.as_str()))\n    }}\n}}"
    );
    o
}

fn alias(name: &str, doc: Option<&str>, ty: &TyExpr) -> String {
    let mut o = String::new();
    if let Some(d) = doc {
        let _ = writeln!(o, "#[doc = {d:?}]");
    }
    let _ = writeln!(o, "pub type {name} = {};", ty.render(&BTreeSet::new()));
    o
}

fn is_null(s: &Value) -> bool {
    s.get("type").and_then(Value::as_str) == Some("null")
}

fn string_enum_values(s: &Value) -> Option<Vec<String>> {
    let e = s.get("enum")?.as_array()?;
    let mut out = Vec::new();
    for v in e {
        out.push(v.as_str()?.to_string());
    }
    if s.get("properties").is_some() {
        return None;
    }
    Some(out)
}

fn tag_value(m: &Value, tag: &str) -> Option<String> {
    let p = m.get("properties")?.get(tag)?;
    if let Some(c) = p.get("const").and_then(Value::as_str) {
        return Some(c.to_string());
    }
    let e = p.get("enum")?.as_array()?;
    if e.len() == 1 {
        return e[0].as_str().map(str::to_owned);
    }
    None
}

/// The property every member pins to one distinct string, if there is one.
fn discriminator(members: &[Value]) -> Option<String> {
    let first = members.first()?.get("properties")?.as_object()?;
    let mut candidates: Vec<&String> = first.keys().collect();
    candidates.sort_by_key(|k| (k.as_str() != "type", k.as_str() != "mode", (*k).clone()));
    'outer: for key in candidates {
        let mut values = BTreeSet::new();
        for m in members {
            match tag_value(m, key) {
                Some(v) => {
                    if !values.insert(v) {
                        continue 'outer;
                    }
                }
                None => continue 'outer,
            }
        }
        return Some(key.clone());
    }
    None
}

/// First paragraph of a description, on one line.
fn doc_of(s: &Value) -> Option<String> {
    let d = s.get("description")?.as_str()?;
    let para = d.split("\n\n").next().unwrap_or(d);
    let line = para.split_whitespace().collect::<Vec<_>>().join(" ");
    // Keep rustdoc from reading code fences or links as anything but text.
    let line = line.replace("```", "'''");
    (!line.is_empty()).then_some(line)
}

const KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "async", "await", "dyn", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "gen",
];

fn field_ident(json: &str) -> String {
    let mut s = snake(json);
    if s.is_empty() {
        s = "field".into();
    }
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s = format!("f_{s}");
    }
    if KEYWORDS.contains(&s.as_str()) {
        if matches!(s.as_str(), "self" | "Self" | "super" | "crate") {
            s.push('_');
        } else {
            s = format!("r#{s}");
        }
    }
    s
}

/// `inProgress` → `in_progress`, `_meta` → `meta`, `text_elements` stays.
pub fn snake(s: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase() {
                if prev_lower && !out.ends_with('_') {
                    out.push('_');
                }
                out.push(c.to_ascii_lowercase());
                prev_lower = false;
            } else {
                out.push(c);
                prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            }
        } else {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            prev_lower = false;
        }
    }
    out.trim_matches('_').to_string()
}

/// `on-request` → `OnRequest`, `inProgress` → `InProgress`, `openai/form` → `OpenaiForm`.
pub fn pascal(s: &str) -> String {
    let mut out = String::new();
    let mut upper_next = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            if upper_next {
                out.push(c.to_ascii_uppercase());
                upper_next = false;
            } else {
                out.push(c);
            }
        } else {
            upper_next = true;
        }
    }
    out
}

fn screaming(method: &str) -> String {
    snake(method).to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names() {
        assert_eq!(snake("inProgress"), "in_progress");
        assert_eq!(snake("_meta"), "meta");
        assert_eq!(snake("text_elements"), "text_elements");
        assert_eq!(snake("httpStatusCode"), "http_status_code");
        assert_eq!(pascal("on-request"), "OnRequest");
        assert_eq!(pascal("inProgress"), "InProgress");
        assert_eq!(pascal("openai/form"), "OpenaiForm");
        assert_eq!(
            screaming("item/agentMessage/delta"),
            "ITEM_AGENT_MESSAGE_DELTA"
        );
        assert_eq!(field_ident("type"), "r#type");
    }

    #[test]
    fn discriminator_prefers_type() {
        let m = vec![
            json!({"properties": {"type": {"enum": ["a"]}, "mode": {"enum": ["x"]}}}),
            json!({"properties": {"type": {"enum": ["b"]}, "mode": {"enum": ["x"]}}}),
        ];
        assert_eq!(discriminator(&m).as_deref(), Some("type"));
        let m = vec![
            json!({"properties": {"mode": {"enum": ["form"]}}}),
            json!({"properties": {"mode": {"enum": ["url"]}}}),
        ];
        assert_eq!(discriminator(&m).as_deref(), Some("mode"));
        let m = vec![json!({"properties": {"a": {"type": "string"}}})];
        assert_eq!(discriminator(&m), None);
    }
}
