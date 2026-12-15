//! The API docs page (`/api/docs`), rendered from the OpenAPI document.
//!
//! Shared by the crate's build script, which renders it once per build so no
//! YAML parser ships in the binary, and by the crate's unit tests. It depends
//! on nothing in the crate. The page is styled with the console's DaisyUI
//! stylesheet and driven by Datastar attributes (filtering, navigation, the
//! token field); every operation gets a Try-it form: its parameters as fields
//! and, when it takes JSON, a body pre-filled from the spec's example or a
//! skeleton of its schema; `assets/try.js` sends it.

use std::fmt::Write;

use serde_json::{Map, Value};

/// The methods an operation may have, in page order.
pub const METHODS: [&str; 7] = ["get", "head", "post", "put", "patch", "delete", "options"];

/// The versioned URLs the page links to.
pub struct Urls<'a> {
    /// The DaisyUI stylesheet (the console's).
    pub css: &'a str,
    /// Datastar.
    pub datastar: &'a str,
    /// The project icon.
    pub icon: &'a str,
    /// The Try-it script.
    pub js: &'a str,
}

/// Whether an operation (`el`, a `details` with `data-q` and `data-m`) passes
/// the filter: every typed word in its text, and the chosen method if any.
/// The same expression on every operation and side link, so it compresses.
const SHOWN: &str = "$_words.every(w =&gt; el.dataset.q.includes(w)) &amp;&amp; (!$_method || el.dataset.m === $_method)";

/// Whether a group (`el`, with `data-g`) has an operation that passes the
/// filter; it reads both signals first, so it reruns when either changes.
const GROUP_SHOWN: &str = "($_words, $_method, [...document.querySelectorAll('details[data-g=&quot;' + el.dataset.g + '&quot;]')].some(d =&gt; $_words.every(w =&gt; d.dataset.q.includes(w)) &amp;&amp; (!$_method || d.dataset.m === $_method)))";

/// Opening an operation by its summary puts it in the address (to share) and
/// marks its side link.
const OPENED: &str = "!el.parentElement.open &amp;&amp; ($_current = el.parentElement.id, history.replaceState(null, '', '#' + $_current))";

/// The badge colour for a method.
fn method_badge(method: &str) -> &'static str {
    match method {
        "get" => "badge-info",
        "post" => "badge-success",
        "put" => "badge-warning",
        "patch" => "badge-secondary",
        "delete" => "badge-error",
        "head" => "badge-neutral",
        _ => "badge-ghost",
    }
}

/// The page for `spec`, linking the assets at `urls`.
///
/// Operations are grouped by their first tag, in the order of the spec's
/// `tags` list (an undeclared tag follows, untagged operations come last as
/// "Other"); each group is a section of the page and of its side navigation.
pub fn render(spec: &Value, urls: &Urls) -> String {
    let mut groups: Vec<Group> = spec["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            Some(Group {
                name: tag["name"].as_str()?.to_owned(),
                description: tag["description"].as_str().unwrap_or_default().to_owned(),
                operations: Vec::new(),
                untagged: false,
            })
        })
        .collect();
    for (path, resource) in object(&spec["paths"]) {
        for method in METHODS {
            if let Some(operation) = resource.get(method) {
                let tagged = operation["tags"][0].as_str();
                let tag = tagged.unwrap_or("Other");
                let untagged = tagged.is_none();
                let index = match groups
                    .iter()
                    .position(|group| group.name == tag && group.untagged == untagged)
                {
                    Some(index) => index,
                    None => {
                        groups.push(Group {
                            name: tag.to_owned(),
                            description: String::new(),
                            operations: Vec::new(),
                            untagged,
                        });
                        groups.len() - 1
                    }
                };
                groups[index]
                    .operations
                    .push((path, method, resource, operation));
            }
        }
    }
    // Untagged operations come last, whatever tags follow them.
    groups.sort_by_key(|group| group.untagged);
    let mut sections = String::new();
    let mut nav = String::new();
    let mut slugs: Vec<String> = Vec::new();
    for (index, group) in groups
        .iter()
        .filter(|group| !group.operations.is_empty())
        .enumerate()
    {
        // Unique and never empty, so every section has its own id.
        let mut slug = slug(&group.name);
        if slug.is_empty() || slugs.contains(&slug) {
            slug = format!("{slug}-{}", index + 1)
                .trim_start_matches('-')
                .to_owned();
        }
        slugs.push(slug.clone());
        let name = escape(&group.name);
        let count = group.operations.len();
        let noun = if count == 1 { "endpoint" } else { "endpoints" };
        let _ = write!(
            nav,
            r##"<li class="menu-title mt-3 flex-row items-center justify-between" data-g="{slug}" data-show="{GROUP_SHOWN}"><a class="hover:text-base-content" href="#tag-{slug}">{name}</a><span class="badge badge-ghost badge-xs">{count}</span></li>"##
        );
        let _ = write!(
            sections,
            r#"<section class="mt-10 scroll-mt-20" id="tag-{slug}" data-g="{slug}" data-show="{GROUP_SHOWN}" aria-labelledby="tag-{slug}-h"><div class="flex items-baseline gap-3 border-b border-base-300 pb-2"><h2 id="tag-{slug}-h" class="text-xl font-bold">{name}</h2><span class="text-sm text-base-content/60">{count} {noun}</span></div>"#
        );
        if !group.description.is_empty() {
            let _ = write!(
                sections,
                r#"<p class="mt-2 mb-3 text-sm text-base-content/70">{}</p>"#,
                escape(&group.description)
            );
        }
        sections.push_str(r#"<div class="space-y-2">"#);
        for (path, method, resource, operation) in &group.operations {
            render_nav_item(&mut nav, &slug, path, method, operation);
            render_operation(
                &mut sections,
                spec,
                &slug,
                path,
                method,
                resource,
                operation,
            );
        }
        sections.push_str("</div></section>");
    }
    let mut schemas = String::new();
    let mut schema_count = 0;
    for (name, schema) in object(&spec["components"]["schemas"]) {
        schema_count += 1;
        let name = escape(name);
        let representation = serde_json::to_string_pretty(schema).unwrap_or_default();
        let _ = write!(
            schemas,
            r#"<details id="schema-{name}" class="collapse collapse-arrow scroll-mt-20 border border-base-300 bg-base-100" data-q="{}" data-show="!$_method &amp;&amp; $_words.every(w =&gt; el.dataset.q.includes(w))"><summary class="collapse-title font-mono text-sm font-semibold">{name}</summary><div class="collapse-content"><pre class="overflow-x-auto rounded-box bg-base-200 p-3 text-xs">{}</pre></div></details>"#,
            name.to_lowercase(),
            escape(&representation)
        );
    }
    let mut description = String::new();
    for paragraph in spec["info"]["description"]
        .as_str()
        .unwrap_or_default()
        .split('\n')
        .filter(|p| !p.trim().is_empty())
    {
        let _ = write!(description, r#"<p class="mb-2">{}</p>"#, escape(paragraph));
    }
    let total = operation_count(spec);
    include_str!("assets/page.html")
        .replace("{{css}}", &escape(urls.css))
        .replace("{{datastar}}", &escape(urls.datastar))
        .replace("{{js}}", &escape(urls.js))
        .replace("{{icon}}", &escape(urls.icon))
        // info.version is the API contract's version (the 1 of /api/v1); the
        // product's comes from Cargo, which sets it for the build script too.
        .replace(
            "{{version}}",
            &escape(spec["info"]["version"].as_str().unwrap_or_default()),
        )
        .replace("{{app_version}}", &escape(env!("CARGO_PKG_VERSION")))
        .replace(
            "{{openapi}}",
            &escape(spec["openapi"].as_str().unwrap_or_default()),
        )
        .replace("{{total}}", &total.to_string())
        .replace("{{schema_count}}", &schema_count.to_string())
        .replace("{{description}}", &description)
        .replace("{{nav}}", &nav)
        .replace("{{groups}}", &sections)
        .replace("{{schemas}}", &schemas)
}

/// One section of the page: a tag and its operations.
struct Group<'a> {
    name: String,
    description: String,
    operations: Vec<(&'a String, &'static str, &'a Value, &'a Value)>,
    /// The operations without a tag ("Other").
    untagged: bool,
}

/// `name` as an id fragment: lower-case letters and digits, `-` between words.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// `path`, escaped, with each `{parameter}` in the primary colour and a line
/// break allowed after each `/` (so a long path wraps between segments).
fn path_markup(path: &str) -> String {
    let text = |part: &str| escape(part).replace('/', "/<wbr>");
    let mut html = String::new();
    for (index, part) in path.split('{').enumerate() {
        if index == 0 {
            html.push_str(&text(part));
        } else if let Some((name, rest)) = part.split_once('}') {
            let _ = write!(
                html,
                r#"<span class="text-primary">&#123;{}}}</span>{}"#,
                text(name),
                text(rest)
            );
        } else {
            let _ = write!(html, "&#123;{}", text(part));
        }
    }
    html
}

/// The words the page's filter matches an operation by, lower-cased.
fn search_text(path: &str, method: &str, operation: &Value) -> String {
    let words = [
        method,
        path,
        operation["operationId"].as_str().unwrap_or_default(),
        operation["summary"].as_str().unwrap_or_default(),
    ];
    escape(&words.join(" ").to_lowercase())
}

fn summary_of(operation: &Value) -> String {
    escape(
        operation["summary"]
            .as_str()
            .or_else(|| operation["operationId"].as_str())
            .unwrap_or_default(),
    )
}

fn render_nav_item(html: &mut String, group: &str, path: &str, method: &str, operation: &Value) {
    let id = escape(operation["operationId"].as_str().unwrap_or_default());
    let verb = method.to_ascii_uppercase();
    let badge = method_badge(method);
    let _ = write!(
        html,
        r##"<li data-op="{id}" data-g="{group}" data-m="{method}" data-q="{}" data-show="{SHOWN}"><a class="dark:aria-[current=location]:inset-ring dark:aria-[current=location]:inset-ring-base-content/45" href="#{id}" title="{verb} {}" data-attr:aria-current="$_current === '{id}' &amp;&amp; 'location'"><span class="badge {badge} badge-xs w-14 shrink-0 font-mono font-bold">{verb}</span><span class="truncate">{}</span></a></li>"##,
        search_text(path, method, operation),
        escape(path),
        summary_of(operation)
    );
}

fn render_operation(
    html: &mut String,
    spec: &Value,
    group: &str,
    path: &str,
    method: &str,
    resource: &Value,
    operation: &Value,
) {
    let verb = method.to_ascii_uppercase();
    let badge = method_badge(method);
    let search = search_text(path, method, operation);
    let shown_path = path_markup(path);
    let path = escape(path);
    let id = escape(operation["operationId"].as_str().unwrap_or_default());
    let summary = summary_of(operation);
    let _ = write!(
        html,
        r##"<details id="{id}" class="collapse collapse-arrow scroll-mt-20 border border-base-300 bg-base-100" data-g="{group}" data-m="{method}" data-q="{search}" data-show="{SHOWN}"><summary class="collapse-title flex flex-wrap items-center gap-x-3 gap-y-1 py-3 sm:flex-nowrap" data-on:click="{OPENED}"><span class="badge {badge} badge-sm w-16 shrink-0 font-mono font-bold">{verb}</span><code class="min-w-0 font-mono text-sm font-semibold">{shown_path}</code><span class="basis-full text-sm text-base-content/70 sm:ml-auto sm:basis-auto sm:text-right">{summary}</span></summary><div class="collapse-content min-w-0 text-sm"><div class="mb-2 flex flex-wrap items-center justify-between gap-2 border-t border-base-300 pt-3 text-xs"><code class="text-base-content/60" title="operationId">{id}</code><a class="link link-primary" href="#{id}">Link to this endpoint</a></div>"##
    );
    if let Some(description) = operation["description"].as_str() {
        let _ = write!(
            html,
            r#"<p class="max-w-prose">{}</p>"#,
            escape(description)
        );
    }

    // The Try-it form: the parameters are its fields, the body its textarea.
    let _ = write!(
        html,
        r#"<form data-try class="my-4 rounded-box border border-base-300 bg-base-200 px-4 pb-4" data-method="{verb}" data-path="{path}" aria-label="Try {verb} {path}">"#
    );
    let mut parameters = resource["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(operation["parameters"].as_array().into_iter().flatten())
        .peekable();
    if parameters.peek().is_some() {
        let _ = write!(
            html,
            r#"<h3 class="{HEADING}">Parameters</h3><div class="divide-y divide-base-300">"#
        );
        for value in parameters {
            render_parameter(html, spec, &id, resolve(spec, value));
        }
        html.push_str("</div>");
    }
    let body = resolve(spec, &operation["requestBody"]);
    if body.is_object() {
        let required = if body["required"] == true {
            r#" <span class="badge badge-error badge-soft badge-xs normal-case">required</span>"#
        } else {
            ""
        };
        let _ = write!(html, r#"<h3 class="{HEADING}">Request body{required}</h3>"#);
        if let Some(text) = body["description"].as_str() {
            let _ = write!(html, r#"<p class="mb-1">{}</p>"#, escape(text));
        }
        render_content(html, &body["content"], true);
        if let Some(media) = body["content"].get("application/json") {
            let example = body_example(spec, media);
            let rows = example.lines().count().clamp(3, 14);
            let _ = write!(
                html,
                r#"<label class="label mt-2 mb-1 text-xs font-semibold" for="{id}-body">JSON body</label><textarea id="{id}-body" class="textarea w-full font-mono text-xs" rows="{rows}" spellcheck="false">{}</textarea>"#,
                escape(&example)
            );
        } else {
            html.push_str(r#"<p class="text-xs text-base-content/60">Try it sends no body here: this body is not JSON.</p>"#);
        }
    }
    let _ = write!(
        html,
        r#"<div class="mt-4 flex flex-wrap items-center gap-3"><button type="submit" class="btn btn-primary btn-sm">Send request</button><span class="text-sm" role="status"></span></div><div data-result></div></form>"#
    );

    let _ = write!(
        html,
        r#"<h3 class="{HEADING}">Responses</h3><ul class="divide-y divide-base-300">"#
    );
    for (status, response) in object(&operation["responses"]) {
        let response = resolve(spec, response);
        let class = match status.as_bytes().first() {
            Some(b'2') => "badge-success",
            Some(b'3') => "badge-info",
            Some(b'4') => "badge-warning",
            Some(b'5') => "badge-error",
            _ => "badge-ghost",
        };
        let status = escape(status);
        let description = escape(response["description"].as_str().unwrap_or_default());
        let _ = write!(
            html,
            r#"<li class="flex gap-3 py-2"><span class="badge {class} badge-outline badge-sm w-16 shrink-0 font-mono font-bold">{status}</span><div class="min-w-0">{description}"#
        );
        render_content(html, &response["content"], false);
        html.push_str("</div></li>");
    }
    html.push_str("</ul></div></details>");
}

/// A section heading inside an operation.
const HEADING: &str =
    "mt-4 mb-2 text-xs font-semibold uppercase tracking-wide text-base-content/60";

/// A labelled field for `parameter` (path, query or header), its description
/// tied to it; a cookie parameter, and a header the browser sets itself, are
/// only described.
fn render_parameter(html: &mut String, spec: &Value, id: &str, parameter: &Value) {
    let name = escape(parameter["name"].as_str().unwrap_or_default());
    let location = escape(parameter["in"].as_str().unwrap_or_default());
    let required = parameter["required"] == true;
    let field = format!("{id}-{location}-{name}");
    let schema = resolve(spec, &parameter["schema"]);
    let hint = example_of(parameter)
        .or_else(|| example_of(schema))
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .or_else(|| {
            let options: Vec<String> = schema["enum"]
                .as_array()?
                .iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .collect();
            Some(options.join(" | "))
        })
        .unwrap_or_default();
    let by_browser = location == "header" && browser_sets(&name);
    let flags = if by_browser {
        r#"<span class="badge badge-ghost badge-xs">set by the browser</span>"#
    } else if required {
        r#"<span class="badge badge-error badge-soft badge-xs">required</span>"#
    } else {
        ""
    };
    let kind = schema_type(schema);
    let kind = if kind.is_empty() {
        String::new()
    } else {
        format!(
            r#"<span class="badge badge-ghost badge-xs font-mono">{}</span>"#,
            escape(&kind)
        )
    };
    let description = parameter["description"]
        .as_str()
        .map(|text| {
            format!(
                r#"<p id="{field}-d" class="text-xs text-base-content/70 sm:col-start-2">{}</p>"#,
                escape(text)
            )
        })
        .unwrap_or_default();
    let described = if description.is_empty() {
        String::new()
    } else {
        format!(r#" aria-describedby="{field}-d""#)
    };
    let _ = write!(
        html,
        r#"<div class="grid gap-x-4 gap-y-1 py-3 sm:grid-cols-[minmax(9rem,14rem)_1fr]"><label for="{field}" class="flex flex-wrap content-start gap-1 sm:row-span-2"><code class="w-full font-mono font-semibold break-all">{name}</code><span class="badge badge-ghost badge-xs">{location}</span>{kind}{flags}</label>"#
    );
    if matches!(location.as_str(), "path" | "query" | "header") && !by_browser {
        let required = if required { " required" } else { "" };
        let placeholder = if hint.is_empty() {
            String::new()
        } else {
            format!(r#" placeholder="{}""#, escape(&hint))
        };
        let _ = write!(
            html,
            r#"<input id="{field}" class="input input-sm w-full font-mono sm:col-start-2" name="{name}" data-in="{location}" autocomplete="off" spellcheck="false"{placeholder}{required}{described}>"#
        );
    }
    let _ = write!(html, "{description}</div>");
}

/// A short name for `schema`'s type: `string`, `integer[]`, `string | null`,
/// or empty when it names none.
fn schema_type(schema: &Value) -> String {
    let base = match &schema["type"] {
        Value::String(kind) => kind.clone(),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" | "),
        _ if schema["enum"].is_array() => "enum".to_owned(),
        _ => String::new(),
    };
    if base == "array" {
        let items = schema_type(&schema["items"]);
        if !items.is_empty() && !items.contains(' ') {
            return format!("{items}[]");
        }
    }
    base
}

/// Whether `name` is a request header `fetch` drops (the Fetch standard's
/// forbidden names), so a field for it would send nothing.
pub fn browser_sets(name: &str) -> bool {
    const FORBIDDEN: [&str; 21] = [
        "accept-charset",
        "accept-encoding",
        "access-control-request-headers",
        "access-control-request-method",
        "connection",
        "content-length",
        "cookie",
        "cookie2",
        "date",
        "dnt",
        "expect",
        "host",
        "keep-alive",
        "origin",
        "referer",
        "set-cookie",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "via",
    ];
    let name = name.to_ascii_lowercase();
    FORBIDDEN.contains(&name.as_str()) || name.starts_with("proxy-") || name.starts_with("sec-")
}

fn render_content(html: &mut String, content: &Value, show_schema: bool) {
    for (media, definition) in object(content) {
        let media = escape(media);
        let _ = write!(
            html,
            r#"<p class="mt-0.5 font-mono text-xs text-base-content/60">{media}"#
        );
        let schema = &definition["schema"];
        let reference = schema["$ref"]
            .as_str()
            .or_else(|| schema["items"]["$ref"].as_str());
        if let Some(name) = reference.and_then(|value| value.strip_prefix("#/components/schemas/"))
        {
            let name = escape(name);
            let _ = write!(
                html,
                r##" · <a class="link link-primary" href="#schema-{name}">{name}</a>"##
            );
        }
        html.push_str("</p>");
        if show_schema && reference.is_none() && schema.is_object() {
            let representation = serde_json::to_string_pretty(schema).unwrap_or_default();
            let _ = write!(
                html,
                r#"<pre class="my-2 overflow-x-auto rounded-box bg-base-300 p-3 text-xs">{}</pre>"#,
                escape(&representation)
            );
        }
    }
}

/// The JSON a request body form starts with: the media type's example, else
/// a skeleton of its schema (pretty-printed; empty when there is none).
pub fn body_example(spec: &Value, media: &Value) -> String {
    let named = || {
        let (_, first) = object(&media["examples"]).next()?;
        resolve(spec, first).get("value").cloned()
    };
    let value = media
        .get("example")
        .cloned()
        .or_else(named)
        .or_else(|| media.get("schema").map(|schema| skeleton(spec, schema, 0)));
    value
        .map(|value| serde_json::to_string_pretty(&value).unwrap_or_default())
        .unwrap_or_default()
}

/// A value of `schema`: its example or default when given, else the required
/// properties (and those with an example or default) of an object, one item
/// of an array, or an empty value of its type.
fn skeleton(spec: &Value, schema: &Value, depth: usize) -> Value {
    let schema = resolve(spec, schema);
    if let Some(value) = example_of(schema).or_else(|| schema.get("default")) {
        return value.clone();
    }
    if let Some(first) = schema["enum"].as_array().and_then(|values| values.first()) {
        return first.clone();
    }
    if depth > 4 {
        return Value::Null;
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(first) = schema[key].as_array().and_then(|choices| {
            choices
                .iter()
                .find(|choice| resolve(spec, choice)["type"] != "null")
        }) {
            return skeleton(spec, first, depth + 1);
        }
    }
    if let Some(parts) = schema["allOf"].as_array() {
        let mut merged = Map::new();
        for part in parts {
            if let Value::Object(fields) = skeleton(spec, part, depth + 1) {
                merged.extend(fields);
            }
        }
        return Value::Object(merged);
    }
    let kind = match &schema["type"] {
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .find(|kind| *kind != "null")
            .unwrap_or("null"),
        kind => kind
            .as_str()
            .unwrap_or(if schema["properties"].is_object() {
                "object"
            } else {
                ""
            }),
    };
    match kind {
        "object" => {
            let required: Vec<&str> = schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut fields = Map::new();
            for (name, property) in object(&schema["properties"]) {
                let resolved = resolve(spec, property);
                if required.contains(&name.as_str())
                    || example_of(resolved).is_some()
                    || resolved.get("default").is_some()
                {
                    fields.insert(name.clone(), skeleton(spec, property, depth + 1));
                }
            }
            Value::Object(fields)
        }
        "array" => match schema.get("items") {
            Some(items) => Value::Array(vec![skeleton(spec, items, depth + 1)]),
            None => Value::Array(Vec::new()),
        },
        "string" => Value::String(String::new()),
        "integer" | "number" => Value::from(0),
        "boolean" => Value::Bool(false),
        _ => Value::Null,
    }
}

/// `example`, or the first of `examples` (a list in a schema; a map of named
/// examples, each with a `value`, on a parameter).
fn example_of(value: &Value) -> Option<&Value> {
    value.get("example").or_else(|| match &value["examples"] {
        Value::Array(list) => list.first(),
        Value::Object(map) => map.values().next().and_then(|e| e.get("value")),
        _ => None,
    })
}

/// How many operations `spec` documents: one Try-it form each.
pub fn operation_count(spec: &Value) -> usize {
    object(&spec["paths"])
        .map(|(_, resource)| {
            METHODS
                .iter()
                .filter(|method| resource.get(**method).is_some())
                .count()
        })
        .sum()
}

fn object(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn resolve<'a>(spec: &'a Value, value: &'a Value) -> &'a Value {
    value["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix('#'))
        .and_then(|pointer| spec.pointer(pointer))
        .unwrap_or(value)
}

/// HTML escaping for text and attribute values; also `{`, so no text can
/// spell a `{{placeholder}}` filled in after it.
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('{', "&#123;")
}
