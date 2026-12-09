//! Generates static service metadata (`crates/opencode-plugin-spec/src/generated/services.rs`)
//! for every service in `contract.json`, plus concrete, `App`-independent PsychoScript record
//! codecs and typed service traits/registrars (`crates/opencode-plugin-runtime/src/generated/`).

use std::collections::BTreeSet;

use super::super::model::{Contract, Member, MemberKind, Service, TypeDef, TypeKind};
use super::super::sig::{self, Param};
use super::super::{GENERATED, Out};
use super::types::{pascal, snake};

fn head(o: &mut Out, doc: &str) {
    o.line(&format!("//! {doc}"));
    o.line(&format!("//! {GENERATED}"));
    o.blank();
}

fn upper(name: &str) -> String {
    snake(name).trim_start_matches("r#").to_ascii_uppercase()
}

fn halves_expr(list: &[String], prefix: &str) -> String {
    let items: Vec<String> = list.iter().map(|h| format!("{prefix}::{}", pascal(h))).collect();
    format!("&[{}]", items.join(", "))
}

fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

/// Static `ServiceSpec` tables for all services in `contract.json` (`opencode-plugin-spec`).
pub fn service_meta(c: &Contract) -> Result<String, String> {
    let mut o = Out::default();
    head(&mut o, "Static service, method, signal, and field descriptors for every contract service.");
    o.line("use crate::{FieldSpec, Half, MethodSpec, ParamSpec, ServiceName, ServiceSpec, SignalSpec};");
    o.blank();
    for s in &c.services {
        let fields: Vec<String> = s
            .members
            .iter()
            .filter(|m| m.kind == MemberKind::Field)
            .map(|m| {
                let ty = escape_str(m.ty.as_deref().unwrap_or("any"));
                format!("FieldSpec {{ name: \"{}\", ty: \"{ty}\" }}", m.name)
            })
            .collect();
        let signals: Vec<String> = s
            .members
            .iter()
            .filter(|m| m.kind == MemberKind::Signal)
            .map(|m| format!("SignalSpec {{ name: \"{}\", halves: {} }}", m.name, halves_expr(&m.halves, "Half")))
            .collect();
        let mut methods = Vec::new();
        for m in s.members.iter().filter(|m| m.kind == MemberKind::Method) {
            let raw_sig = m.sig.as_deref().ok_or_else(|| format!("{}.{}: method missing sig", s.name, m.name))?;
            let parsed = sig::parse_sig(raw_sig).map_err(|e| format!("{}.{}: {e}", s.name, m.name))?;
            let params: Vec<String> = parsed
                .params
                .iter()
                .map(|p| {
                    let (inner, optional) = sig::strip_optional(&p.ty);
                    let pname = p.name.as_deref().unwrap_or("");
                    format!("ParamSpec {{ name: \"{pname}\", ty: \"{}\", optional: {optional} }}", escape_str(inner))
                })
                .collect();
            methods.push(format!(
                "MethodSpec {{ name: \"{}\", yields: {}, halves: {}, params: &[{}], ret: \"{}\" }}",
                m.name,
                m.yields,
                halves_expr(&m.halves, "Half"),
                params.join(", "),
                escape_str(&parsed.ret),
            ));
        }
        o.line(&format!("/// Static contract descriptor for the `{}` service.", s.name));
        o.line(&format!("pub static {}_SERVICE: ServiceSpec = ServiceSpec {{", upper(&s.name)));
        o.line(&format!("    name: \"{}\",", s.name));
        o.line(&format!("    halves: {},", halves_expr(&s.halves, "Half")));
        o.line(&format!("    fields: &[{}],", fields.join(", ")));
        if methods.is_empty() {
            o.line("    methods: &[],");
        } else {
            o.line("    methods: &[");
            for line in methods {
                o.line(&format!("        {line},"));
            }
            o.line("    ],");
        }
        o.line(&format!("    signals: &[{}],", signals.join(", ")));
        o.line("};");
        o.blank();
    }
    o.line("impl ServiceName {");
    o.line("    /// Static contract descriptor for this service.");
    o.line("    pub fn spec(self) -> &'static ServiceSpec {");
    o.line("        match self {");
    for s in &c.services {
        o.line(&format!("            Self::{} => &{}_SERVICE,", s.name, upper(&s.name)));
    }
    o.line("        }");
    o.line("    }");
    o.blank();
    o.line("    /// Returns the canonical contract error when this service is requested in a disallowed `half`.");
    o.line("    pub fn check_half(self, half: Half) -> Result<(), String> {");
    o.line("        self.spec().check_half(half)");
    o.line("    }");
    o.blank();
    o.line("    /// Static signal property names available on this service in `half`.");
    o.line("    pub fn signals_for(self, half: Half) -> &'static [&'static str] {");
    o.line("        match self {");
    for s in &c.services {
        let win = signal_names_for(s, "window");
        let app = signal_names_for(s, "app");
        if win == app {
            o.line(&format!("            Self::{} => &[{}],", s.name, quote_list(&win)));
        } else {
            o.line(&format!("            Self::{} => match half {{", s.name));
            o.line(&format!("                Half::Window => &[{}],", quote_list(&win)));
            o.line(&format!("                Half::App => &[{}],", quote_list(&app)));
            o.line("            },");
        }
    }
    o.line("        }");
    o.line("    }");
    o.blank();
    o.line("    /// Static read-only field property names on this service.");
    o.line("    pub fn fields(self) -> &'static [&'static str] {");
    o.line("        match self {");
    for s in &c.services {
        let names: Vec<&str> = s.members.iter().filter(|m| m.kind == MemberKind::Field).map(|m| m.name.as_str()).collect();
        o.line(&format!("            Self::{} => &[{}],", s.name, quote_list(&names)));
    }
    o.line("        }");
    o.line("    }");
    o.line("}");
    Ok(o.finish())
}

fn signal_names_for<'a>(s: &'a Service, half: &str) -> Vec<&'a str> {
    s.members
        .iter()
        .filter(|m| m.kind == MemberKind::Signal)
        .filter(|m| {
            let allowed = if m.halves.is_empty() { &s.halves } else { &m.halves };
            allowed.iter().any(|h| h == half)
        })
        .map(|m| m.name.as_str())
        .collect()
}

fn quote_list(items: &[&str]) -> String {
    items.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ")
}

/// Validates `"fieldDecode": true` records in `contract.json`.
pub fn validate_field_decode(c: &Contract, t: &TypeDef, errors: &mut Vec<String>) {
    if !t.field_decode {
        return;
    }
    if !t.rust || t.kind != TypeKind::Record {
        errors.push(format!("`{}`: `fieldDecode` requires `kind: \"record\"` and `rust: true`", t.name));
        return;
    }
    for f in c.fields_of(t) {
        let (inner, optional) = sig::strip_optional(&f.ty);
        let supported = matches!(inner, "string" | "IconName" | "number" | "integer" | "boolean")
            || c.enum_def(inner).is_some_and(|e| e.rust);
        if !optional || !supported {
            errors.push(format!(
                "{}.{}: `fieldDecode` only supports optional scalar or `rust: true` enum fields, found `{}`",
                t.name, f.name, f.ty
            ));
        }
    }
}

/// Concrete PsychoScript record codecs and typed service bindings for `opencode-plugin-runtime`.
pub fn runtime_files(c: &Contract) -> Result<Vec<(String, String)>, String> {
    let services: Vec<&Service> = c.services.iter().filter(|s| s.rust).collect();
    let mut mod_rs = Out::default();
    head(&mut mod_rs, "Generated PsychoScript record codecs and typed host service bindings.");
    mod_rs.line("#![forbid(unsafe_code)]");
    mod_rs.blank();
    mod_rs.line("pub mod records;");
    mod_rs.line("pub mod services;");

    Ok(vec![
        ("mod.rs".to_owned(), mod_rs.finish()),
        ("records.rs".to_owned(), runtime_records(c, &services)?),
        ("services.rs".to_owned(), runtime_services(c, &services)?),
    ])
}

#[derive(Clone)]
struct TypeSet {
    input_records: BTreeSet<String>,
    output_records: BTreeSet<String>,
    output_enums: BTreeSet<String>,
}

fn collect_types(c: &Contract, services: &[&Service]) -> Result<TypeSet, String> {
    let mut set = TypeSet {
        input_records: BTreeSet::new(),
        output_records: BTreeSet::new(),
        output_enums: BTreeSet::new(),
    };
    for s in services {
        for m in &s.members {
            if m.kind == MemberKind::Method {
                let raw = m.sig.as_deref().ok_or_else(|| format!("{}.{}: missing sig", s.name, m.name))?;
                let parsed = sig::parse_sig(raw).map_err(|e| format!("{}.{}: {e}", s.name, m.name))?;
                for p in &parsed.params {
                    let (inner, _) = sig::strip_optional(&p.ty);
                    if let Some(t) = c.type_def(inner)
                        && t.rust
                        && t.kind == TypeKind::Record
                    {
                        set.input_records.insert(t.name.clone());
                    }
                }
                collect_output_type(c, &parsed.ret, &mut set);
            } else if m.kind == MemberKind::Signal
                && let Some(payload) = &m.payload
            {
                for part in sig::split_top(payload, ',') {
                    collect_output_type(c, &part, &mut set);
                }
            }
        }
    }
    Ok(set)
}

fn collect_output_type(c: &Contract, ty: &str, set: &mut TypeSet) {
    let (inner, _) = sig::strip_optional(sig::unwrap_parens(ty));
    if let Some(body) = inner.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let body = body.trim();
        if let Some(val) = body.strip_prefix("[string]:") {
            collect_output_type(c, val.trim(), set);
        } else {
            collect_output_type(c, body, set);
        }
        return;
    }
    if let Some(e) = c.enum_def(inner)
        && e.rust
    {
        set.output_enums.insert(e.name.clone());
        return;
    }
    if let Some(t) = c.type_def(inner)
        && t.rust
        && t.kind == TypeKind::Record
        && set.output_records.insert(t.name.clone())
    {
        for f in c.fields_of(t) {
            collect_output_type(c, &f.ty, set);
        }
    }
}

fn runtime_records(c: &Contract, services: &[&Service]) -> Result<String, String> {
    let types = collect_types(c, services)?;
    let mut o = Out::default();
    head(&mut o, "Static property keys, field decoders, and encoders for bound contract records and enums.");
    o.line("#![forbid(unsafe_code)]");
    o.line("#![allow(dead_code, unused_imports)]");
    o.blank();
    o.line("use std::collections::BTreeMap;");
    o.blank();
    o.line("use opencode_plugin_spec as spec;");
    o.line("use rune_psychoscript::bridge::{HostCtx, Key, Val};");
    o.line("use rune_psychoscript::{Data, JsError, JsResult};");
    o.blank();
    o.line("use crate::bindings::{EncodeData, EncodeVal};");
    o.line("use crate::js::record;");

    for ename in &types.output_enums {
        o.blank();
        o.line(&format!("impl EncodeVal for spec::{ename} {{"));
        o.line("    #[inline]");
        o.line("    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {");
        o.line("        ctx.new_str(self.as_str())");
        o.line("    }");
        o.line("}");
        o.blank();
        o.line(&format!("impl EncodeData for spec::{ename} {{"));
        o.line("    #[inline]");
        o.line("    fn encode_data(self) -> Data {");
        o.line("        Data::String(self.as_str().to_owned())");
        o.line("    }");
        o.line("}");
    }

    let all_records: BTreeSet<&str> = types
        .input_records
        .iter()
        .chain(&types.output_records)
        .map(String::as_str)
        .collect();

    for rname in all_records {
        let Some(t) = c.type_def(rname) else { continue };
        let fields = c.fields_of(t);
        let mod_name = snake(&t.name);
        o.blank();
        o.line(&format!("/// Static property keys for `{}` (zero dynamic key interning).", t.name));
        o.line(&format!("pub mod {mod_name} {{"));
        if t.field_decode {
            o.line("    use opencode_plugin_spec as spec;");
            o.line("    use rune_psychoscript::bridge::{HostCtx, Key, Val};");
            o.line("    use rune_psychoscript::{JsError, JsResult};");
        } else {
            o.line("    use rune_psychoscript::bridge::Key;");
        }
        for f in &fields {
            let u = upper(&f.name);
            o.line(&format!("    pub const FIELD_{u}: &str = \"{}\";", f.name));
            o.line(&format!("    pub const KEY_{u}: Key = Key::new(\"{}\");", f.name));
        }
        if t.field_decode {
            o.blank();
            o.line(&format!("    /// Reads `{}` directly from a JS object using static keys.", t.name));
            o.line(&format!("    pub fn decode_fields(ctx: &HostCtx<'_>, obj: Val) -> JsResult<spec::{}> {{", t.name));
            o.line(&format!("        let mut out = spec::{}::default();", t.name));
            for f in &fields {
                let (inner, _) = sig::strip_optional(&f.ty);
                let field_rs = snake(&f.name);
                let key = format!("KEY_{}", upper(&f.name));
                match inner {
                    "string" | "IconName" => {
                        o.line(&format!("        out.{field_rs} = ctx.obj_get(obj, {key}).and_then(|v| ctx.as_str(v));"));
                    }
                    "integer" => {
                        o.line(&format!("        out.{field_rs} = ctx.obj_get_f64(obj, {key}).map(|n| n as i64);"));
                    }
                    "number" => {
                        o.line(&format!("        out.{field_rs} = ctx.obj_get_f64(obj, {key});"));
                    }
                    "boolean" => {
                        o.line(&format!("        out.{field_rs} = ctx.obj_get(obj, {key}).and_then(Val::as_bool);"));
                    }
                    enum_name if c.enum_def(enum_name).is_some_and(|e| e.rust) => {
                        o.line(&format!("        if let Some(raw) = ctx.obj_get(obj, {key}).and_then(|v| ctx.as_str(v)) {{"));
                        o.line(&format!(
                            "            out.{field_rs} = Some(spec::{enum_name}::parse(&raw).ok_or_else(|| JsError::runtime(format!(\"{}: unknown {} {{raw:?}}\")))?);",
                            t.name, f.name
                        ));
                        o.line("        }");
                    }
                    other => {
                        return Err(format!("{}.{}: unsupported fieldDecode type `{other}`", t.name, f.name));
                    }
                }
            }
            o.line("        Ok(out)");
            o.line("    }");
        }
        o.line("}");

        if types.output_records.contains(rname) {
            o.blank();
            o.line(&format!("impl EncodeVal for spec::{} {{", t.name));
            o.line("    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {");
            for f in &fields {
                let (_, optional) = sig::strip_optional(&f.ty);
                let field_rs = snake(&f.name);
                let var = format!("v_{}", field_rs.trim_start_matches("r#"));
                if optional {
                    o.line(&format!("        let {var} = self.{field_rs}.map(|v| v.encode_val(ctx));"));
                } else {
                    o.line(&format!("        let {var} = self.{field_rs}.encode_val(ctx);"));
                }
            }
            o.line(&format!("        record(ctx, {}, |out| {{", fields.len()));
            for f in &fields {
                let (_, optional) = sig::strip_optional(&f.ty);
                let field_rs = snake(&f.name);
                let var = format!("v_{}", field_rs.trim_start_matches("r#"));
                let key = format!("{mod_name}::KEY_{}", upper(&f.name));
                if optional {
                    o.line(&format!("            if let Some(v) = {var} {{ out.key_val({key}, v); }}"));
                } else {
                    o.line(&format!("            out.key_val({key}, {var});"));
                }
            }
            o.line("        })");
            o.line("    }");
            o.line("}");
            o.blank();
            o.line(&format!("impl EncodeData for spec::{} {{", t.name));
            o.line("    fn encode_data(self) -> Data {");
            o.line("        let mut out = BTreeMap::new();");
            for f in &fields {
                let (_, optional) = sig::strip_optional(&f.ty);
                let field_rs = snake(&f.name);
                let key = format!("{mod_name}::FIELD_{}", upper(&f.name));
                if optional {
                    o.line(&format!("        if let Some(v) = self.{field_rs} {{ out.insert({key}.to_owned(), v.encode_data()); }}"));
                } else {
                    o.line(&format!("        out.insert({key}.to_owned(), self.{field_rs}.encode_data());"));
                }
            }
            o.line("        Data::Map(out)");
            o.line("    }");
            o.line("}");
        }
    }
    Ok(o.finish())
}

enum ParamCodec {
    Direct { rust_ty: String, decode_expr: String },
}

fn map_param(c: &Contract, owner: &str, index: usize, p: &Param) -> Result<ParamCodec, String> {
    let (inner, optional) = sig::strip_optional(sig::unwrap_parens(&p.ty));
    if let Some(body) = inner.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let body = body.trim();
        if body == "[string]: any" && optional {
            return Ok(ParamCodec::Direct {
                rust_ty: "Option<Val>".to_owned(),
                decode_expr: format!("arg_opt_val(args, {index})"),
            });
        }
        if body == "string" && !optional {
            return Ok(ParamCodec::Direct {
                rust_ty: "Vec<String>".to_owned(),
                decode_expr: format!("arg_str_vec(ctx, args, {index})?"),
            });
        }
        return Err(format!("{owner}: unsupported collection param type `{}`", p.ty));
    }
    let (rust_ty, decode_expr) = match (inner, optional) {
        ("string" | "IconName", false) => ("String".to_owned(), format!("arg_str(ctx, args, {index})?")),
        ("string" | "IconName", true) => ("Option<String>".to_owned(), format!("arg_opt_str(ctx, args, {index})?")),
        ("number", false) => ("f64".to_owned(), format!("arg_f64(args, {index})?")),
        ("number", true) => ("Option<f64>".to_owned(), format!("arg_opt_f64(args, {index})?")),
        ("integer", false) => ("i64".to_owned(), format!("arg_i64(args, {index})?")),
        ("integer", true) => ("Option<i64>".to_owned(), format!("arg_opt_i64(args, {index})?")),
        ("boolean", false) => ("bool".to_owned(), format!("arg_bool(args, {index})?")),
        ("boolean", true) => ("Option<bool>".to_owned(), format!("arg_opt_bool(args, {index})?")),
        (name, opt) => {
            if let Some(e) = c.enum_def(name)
                && e.rust
            {
                if opt {
                    (
                        format!("Option<spec::{name}>"),
                        format!("arg_opt_enum(ctx, args, {index}, \"{name}\", spec::{name}::parse)?"),
                    )
                } else {
                    (
                        format!("spec::{name}"),
                        format!("arg_enum(ctx, args, {index}, \"{name}\", spec::{name}::parse)?"),
                    )
                }
            } else if let Some(t) = c.type_def(name)
                && t.rust
                && t.kind == TypeKind::Record
            {
                if opt && t.field_decode {
                    let mod_name = snake(name);
                    (
                        format!("spec::{name}"),
                        format!(
                            "match arg_opt_val(args, {index}) {{ Some(v) => records::{mod_name}::decode_fields(ctx, v)?, None => spec::{name}::default() }}"
                        ),
                    )
                } else if opt {
                    (
                        format!("spec::{name}"),
                        format!("arg_opt_decode::<spec::{name}>(ctx, args, {index}, \"{name}\")?"),
                    )
                } else {
                    (
                        format!("spec::{name}"),
                        format!("arg_decode::<spec::{name}>(ctx, args, {index}, \"{name}\")?"),
                    )
                }
            } else {
                return Err(format!(
                    "{owner}: unsupported param type `{}` (mark referenced record/enum `rust: true`)",
                    p.ty
                ));
            }
        }
    };
    Ok(ParamCodec::Direct { rust_ty, decode_expr })
}

struct SyncReturn {
    rust_ty: String,
    uses_encoded: bool,
}

fn map_sync_return(c: &Contract, owner: &str, ret: &str) -> Result<SyncReturn, String> {
    let ret = ret.trim();
    if ret.is_empty() || ret == "()" {
        return Ok(SyncReturn { rust_ty: "()".to_owned(), uses_encoded: false });
    }
    let (inner, optional) = sig::strip_optional(sig::unwrap_parens(ret));
    if let Some(body) = inner.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let body = body.trim();
        let elem = map_plain_value_type(c, owner, body)?;
        let base = if optional { format!("Option<Vec<{elem}>>") } else { format!("Vec<{elem}>") };
        return Ok(SyncReturn { rust_ty: format!("Encoded<{base}>"), uses_encoded: true });
    }
    match (inner, optional) {
        ("boolean", false) => Ok(SyncReturn { rust_ty: "bool".to_owned(), uses_encoded: false }),
        ("boolean", true) => Ok(SyncReturn { rust_ty: "Option<bool>".to_owned(), uses_encoded: false }),
        ("number", false) => Ok(SyncReturn { rust_ty: "f64".to_owned(), uses_encoded: false }),
        ("number", true) => Ok(SyncReturn { rust_ty: "Option<f64>".to_owned(), uses_encoded: false }),
        ("integer", false) => Ok(SyncReturn { rust_ty: "i64".to_owned(), uses_encoded: false }),
        ("integer", true) => Ok(SyncReturn { rust_ty: "Option<i64>".to_owned(), uses_encoded: false }),
        ("string" | "IconName", false) => Ok(SyncReturn { rust_ty: "Encoded<String>".to_owned(), uses_encoded: true }),
        ("string" | "IconName", true) => Ok(SyncReturn { rust_ty: "Option<String>".to_owned(), uses_encoded: false }),
        (name, opt) => {
            if let Some(e) = c.enum_def(name)
                && e.rust
            {
                let rust_ty = if opt { format!("Option<spec::{name}>") } else { format!("spec::{name}") };
                Ok(SyncReturn { rust_ty, uses_encoded: false })
            } else if let Some(t) = c.type_def(name)
                && t.rust
                && t.kind == TypeKind::Record
            {
                let base = if opt { format!("Option<spec::{name}>") } else { format!("spec::{name}") };
                Ok(SyncReturn { rust_ty: format!("Encoded<{base}>"), uses_encoded: true })
            } else {
                Err(format!("{owner}: unsupported sync return type `{ret}` (mark referenced record/enum `rust: true`)"))
            }
        }
    }
}

fn map_async_return(c: &Contract, owner: &str, ret: &str) -> Result<String, String> {
    let ret = ret.trim();
    if ret.is_empty() || ret == "()" {
        return Ok("()".to_owned());
    }
    let (inner, optional) = sig::strip_optional(sig::unwrap_parens(ret));
    if let Some(body) = inner.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
        let body = body.trim();
        let elem = map_plain_value_type(c, owner, body)?;
        return Ok(if optional { format!("Option<Vec<{elem}>>") } else { format!("Vec<{elem}>") });
    }
    match map_plain_value_type(c, owner, inner) {
        Ok(ty) => Ok(if optional { format!("Option<{ty}>") } else { ty }),
        // Non-`rust` records holding opaque host handles (e.g. `ClipboardImageResult`) complete via `Data`.
        Err(_) if c.type_def(inner).is_some() => Ok("Data".to_owned()),
        Err(e) => Err(e),
    }
}

fn map_plain_value_type(c: &Contract, owner: &str, ty: &str) -> Result<String, String> {
    match ty {
        "string" | "IconName" => Ok("String".to_owned()),
        "number" => Ok("f64".to_owned()),
        "integer" => Ok("i64".to_owned()),
        "boolean" => Ok("bool".to_owned()),
        name if c.enum_def(name).is_some_and(|e| e.rust) => Ok(format!("spec::{name}")),
        name if c.type_def(name).is_some_and(|t| t.rust && t.kind == TypeKind::Record) => Ok(format!("spec::{name}")),
        other => Err(format!("{owner}: unsupported value type `{other}` (mark it `rust: true`)")),
    }
}

fn runtime_services(c: &Contract, services: &[&Service]) -> Result<String, String> {
    let mut o = Out::default();
    head(&mut o, "Typed PsychoScript host service traits, static key tables, and registrars.");
    o.line("#![forbid(unsafe_code)]");
    o.line("#![allow(dead_code, unused_imports)]");
    o.blank();
    o.line("use std::rc::Rc;");
    o.blank();
    o.line("use opencode_plugin_spec as spec;");
    o.line("use rune_psychoscript::bridge::{HostCtx, Key, Val};");
    o.line("use rune_psychoscript::{Data, JsResult};");
    o.blank();
    o.line("use crate::bindings::{");
    o.line("    EncodeVal, Encoded, TypedCompleter, arg_enum, arg_opt_enum, arg_opt_val, async_method_key,");
    o.line("    check_method_half, check_service_half, method_key,");
    o.line("};");
    o.line("use crate::generated::records;");
    o.line("use crate::js::{");
    o.line("    arg_bool, arg_decode, arg_f64, arg_i64, arg_opt_bool, arg_opt_decode, arg_opt_f64,");
    o.line("    arg_opt_i64, arg_opt_str, arg_str, arg_str_vec,");
    o.line("};");

    for s in services {
        emit_service_mod(&mut o, c, s)?;
    }
    Ok(o.finish())
}

fn emit_service_mod(o: &mut Out, c: &Contract, s: &Service) -> Result<(), String> {
    let mod_name = snake(&s.name);
    let methods: Vec<&Member> = s.members.iter().filter(|m| m.kind == MemberKind::Method).collect();
    let fields: Vec<&Member> = s.members.iter().filter(|m| m.kind == MemberKind::Field).collect();
    let signals_win = signal_names_for(s, "window");
    let signals_app = signal_names_for(s, "app");

    o.blank();
    o.line(&format!("/// Typed host bindings for the `{}` service.", s.name));
    o.line(&format!("pub mod {mod_name} {{"));
    o.line("    use super::*;");
    o.blank();
    o.line(&format!("    pub const SERVICE: &str = \"{}\";", s.name));
    o.line(&format!("    pub const HALVES: &[spec::Half] = {};", halves_expr(&s.halves, "spec::Half")));
    if signals_win == signals_app {
        o.line(&format!("    pub const SIGNALS: &[&str] = &[{}];", quote_list(&signals_win)));
    } else {
        o.line("    pub const fn signals(half: spec::Half) -> &'static [&'static str] {");
        o.line("        match half {");
        o.line(&format!("            spec::Half::Window => &[{}],", quote_list(&signals_win)));
        o.line(&format!("            spec::Half::App => &[{}],", quote_list(&signals_app)));
        o.line("        }");
        o.line("    }");
    }
    for f in &fields {
        o.line(&format!("    pub const KEY_{}: Key = Key::new(\"{}\");", upper(&f.name), f.name));
    }
    for m in &methods {
        o.line(&format!("    pub const KEY_{}: Key = Key::new(\"{}\");", upper(&m.name), m.name));
        if !m.halves.is_empty() {
            o.line(&format!(
                "    pub const HALVES_{}: &[spec::Half] = {};",
                upper(&m.name),
                halves_expr(&m.halves, "spec::Half")
            ));
        }
    }
    o.blank();
    o.line(&format!("    /// Typed host implementation trait for `{}`.", s.name));
    o.line("    pub trait Service: 'static {");

    struct ParsedMethod<'a> {
        member: &'a Member,
        rs_name: String,
        params: Vec<(String, ParamCodec)>,
        sync_ret: Option<SyncReturn>,
        async_ret: Option<String>,
    }

    let mut parsed_methods = Vec::with_capacity(methods.len());
    for m in &methods {
        let owner = format!("{}.{}", s.name, m.name);
        let raw_sig = m.sig.as_deref().ok_or_else(|| format!("{owner}: missing sig"))?;
        let parsed = sig::parse_sig(raw_sig).map_err(|e| format!("{owner}: {e}"))?;
        let mut params = Vec::with_capacity(parsed.params.len());
        for (i, p) in parsed.params.iter().enumerate() {
            let pname = p.name.as_deref().map(snake).unwrap_or_else(|| format!("arg{i}"));
            let codec = map_param(c, &owner, i, p)?;
            params.push((pname, codec));
        }
        let rs_name = snake(&m.name);
        let mut sig_args = vec!["&self".to_owned(), "ctx: &mut HostCtx<'_>".to_owned()];
        for (pname, ParamCodec::Direct { rust_ty, .. }) in &params {
            sig_args.push(format!("{pname}: {rust_ty}"));
        }
        o.line(&format!("        /// {}", m.doc));
        if m.yields {
            let async_ty = map_async_return(c, &owner, &parsed.ret)?;
            sig_args.push(format!("done: TypedCompleter<{async_ty}>"));
            o.line(&format!("        fn {rs_name}({}) -> JsResult<()>;", sig_args.join(", ")));
            parsed_methods.push(ParsedMethod {
                member: m,
                rs_name,
                params,
                sync_ret: None,
                async_ret: Some(async_ty),
            });
        } else {
            let sync_ret = map_sync_return(c, &owner, &parsed.ret)?;
            o.line(&format!("        fn {rs_name}({}) -> JsResult<{}>;", sig_args.join(", "), sync_ret.rust_ty));
            parsed_methods.push(ParsedMethod {
                member: m,
                rs_name,
                params,
                sync_ret: Some(sync_ret),
                async_ret: None,
            });
        }
    }
    o.line("    }");
    o.blank();
    o.line(&format!(
        "    /// Registers all `{}` methods on `obj` using static keys after checking `half`.",
        s.name
    ));
    o.line("    pub fn register<S: Service>(ctx: &mut HostCtx<'_>, obj: Val, half: spec::Half, svc: Rc<S>) -> JsResult<()> {");
    o.line("        check_service_half(SERVICE, HALVES, half)?;");
    let count = parsed_methods.len();
    for (idx, pm) in parsed_methods.iter().enumerate() {
        let is_last = idx + 1 == count;
        let handle = if is_last {
            "svc".to_owned()
        } else {
            let name = format!("svc_{idx}");
            o.line(&format!("        let {name} = Rc::clone(&svc);"));
            name
        };
        let key = format!("KEY_{}", upper(&pm.member.name));
        let args_ident = if pm.params.is_empty() { "_args" } else { "args" };
        let locals: Vec<String> = (0..pm.params.len()).map(|i| format!("p{i}")).collect();
        let call_args: Vec<&str> = std::iter::once("ctx")
            .chain(locals.iter().map(String::as_str))
            .collect();
        if pm.async_ret.is_some() {
            o.line(&format!("        async_method_key(ctx, obj, {key}, move |ctx, {args_ident}, done| {{"));
            if !pm.member.halves.is_empty() {
                let mh = format!("HALVES_{}", upper(&pm.member.name));
                o.line(&format!("            check_method_half(SERVICE, {key}.as_str(), HALVES, {mh}, half)?;"));
            }
            for (i, (_, ParamCodec::Direct { decode_expr, .. })) in pm.params.iter().enumerate() {
                o.line(&format!("            let p{i} = {decode_expr};"));
            }
            o.line(&format!(
                "            {handle}.{}({}, TypedCompleter::new(done))",
                pm.rs_name,
                call_args.join(", ")
            ));
            o.line("        })?;");
        } else if let Some(sr) = &pm.sync_ret {
            o.line(&format!("        method_key(ctx, obj, {key}, move |ctx, {args_ident}| {{"));
            if !pm.member.halves.is_empty() {
                let mh = format!("HALVES_{}", upper(&pm.member.name));
                o.line(&format!("            check_method_half(SERVICE, {key}.as_str(), HALVES, {mh}, half)?;"));
            }
            for (i, (_, ParamCodec::Direct { decode_expr, .. })) in pm.params.iter().enumerate() {
                o.line(&format!("            let p{i} = {decode_expr};"));
            }
            let call = format!("{handle}.{}({})?", pm.rs_name, call_args.join(", "));
            if sr.uses_encoded {
                o.line(&format!("            Ok({call}.into_val(ctx))"));
            } else {
                o.line(&format!("            Ok({call}.encode_val(ctx))"));
            }
            o.line("        });");
        }
    }
    o.line("        Ok(())");
    o.line("    }");
    o.line("}");
    Ok(())
}
