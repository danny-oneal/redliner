//! The OpenAPI front end: Swagger 2.0 / OpenAPI 3.x to a [`Draft`](crate::draft::Draft).

pub mod doc;

use serde_json::Value;

use crate::draft::{Draft, PoolDraft, Protocol, RequestDraft, ScenarioDraft};
use crate::ImportError;
use doc::{base_url, body_content_type, body_example, params, resolve, version, Location};

/// Where the document came from and how much of it to make live.
#[derive(Debug, Clone)]
pub struct OpenapiOpts {
    /// For the header comment, e.g. `OpenAPI document petstore.yaml`.
    pub source: String,
    /// The URL the spec was fetched from; relative servers resolve against it.
    pub spec_url: Option<reqwest::Url>,
    /// Overrides the spec's server.
    pub base_url: Option<String>,
    /// Write POST/PUT/PATCH/DELETE live instead of commented out.
    pub include_unsafe: bool,
}

/// Safe methods first; OPTIONS and TRACE are noted and skipped.
const METHODS: [&str; 6] = ["get", "head", "post", "put", "patch", "delete"];

/// One scenario per operation, in path order.
pub fn draft(doc: &Value, opts: &OpenapiOpts) -> Result<Draft, ImportError> {
    let ver = version(doc)?;
    let mut url = base_url(doc, ver, opts.spec_url.as_ref(), opts.base_url.as_deref())?;
    // redliner appends each path to a rest target.url, so rejects one with a
    // query string or fragment.
    let query = url.find(['?', '#']);
    if let Some(at) = query {
        url.truncate(at);
        url.truncate(url.trim_end_matches('/').len());
    }
    let mut d = Draft::new(opts.source.clone(), url, Protocol::Rest);
    if query.is_some() {
        // Not echoed: a query string can hold a key.
        d.notes.push(
            "the base URL's query string or fragment was not written (target.url cannot carry one); \
             add its query parameters to each scenario's path"
                .into(),
        );
    }
    let declared = |v: Option<&Value>| {
        v.is_some_and(|v| {
            v.as_array().is_some_and(|a| !a.is_empty()) || v.as_object().is_some_and(|o| !o.is_empty())
        })
    };
    if declared(doc.get("security"))
        || declared(doc.pointer("/components/securitySchemes"))
        || declared(doc.get("securityDefinitions"))
    {
        d.notes.push("this API declares security schemes; set target.auth or pass --bearer-env".into());
    }

    let mut commented = 0;
    // Notes for skipped paths and operations, repeated in the error if nothing is left.
    let mut skipped: Vec<String> = Vec::new();
    for (path, item) in doc.get("paths").and_then(Value::as_object).into_iter().flatten() {
        let Some(item) = resolve(doc, item) else {
            let r = item.get("$ref").and_then(Value::as_str).unwrap_or_default();
            let note = match r.starts_with('#') {
                true => format!("{path}: skipped — its path item uses an unresolvable $ref"),
                false => format!("{path}: skipped — its path item uses an external $ref ({r})"),
            };
            skipped.push(note.clone());
            d.notes.push(note);
            continue;
        };
        for method in METHODS {
            let Some(op) = item.get(method) else { continue };
            let upper = method.to_ascii_uppercase();
            let ps = match params(doc, ver, item, op) {
                Ok(ps) => ps,
                Err(reason) => {
                    let note = format!("{upper} {path}: skipped — {reason}");
                    skipped.push(note.clone());
                    d.notes.push(note);
                    continue;
                }
            };
            let base = op
                .get("operationId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map_or_else(|| format!("{upper} {path}"), String::from);
            let name = d.scenario_name(&base);
            let own_server = [op, item]
                .iter()
                .find_map(|v| v.get("servers")?.get(0)?.get("url")?.as_str());
            if let Some(url) = own_server {
                d.notes.push(format!(
                    "{name}: the spec gives it its own server ({}); the draft sends it to target.url",
                    crate::scrub(url, false)
                ));
            }

            let (mut path_pools, mut query, mut headers) = (Vec::new(), Vec::new(), Vec::new());
            for p in ps {
                let wanted = p.location == Location::Path || p.required;
                if !wanted {
                    continue;
                }
                if p.location == Location::Cookie {
                    d.notes.push(format!("{name}: cookie parameter {} skipped", p.name));
                    continue;
                }
                if p.location == Location::Header
                    && (p.name.eq_ignore_ascii_case("accept") || p.name.eq_ignore_ascii_case("content-type"))
                {
                    continue; // OpenAPI: these header parameters SHALL be ignored
                }
                if p.location == Location::Header
                    && reqwest::header::HeaderName::from_bytes(p.name.as_bytes()).is_err()
                {
                    d.notes.push(format!(
                        "{name}: header parameter {:?} skipped: not a valid HTTP header name",
                        p.name
                    ));
                    continue;
                }
                if p.location == Location::Header && p.name.eq_ignore_ascii_case("authorization") {
                    d.notes.push(format!(
                        "{name}: Authorization header parameter skipped; set target.auth or pass --bearer-env"
                    ));
                    continue;
                }
                let pool = d.add_pool(
                    &format!("{name}_{}", p.name),
                    PoolDraft { values: p.values, todo: p.todo },
                );
                let placeholder = format!("{{{{{pool}}}}}");
                match p.location {
                    Location::Path => path_pools.push((p.name, placeholder)),
                    Location::Query => query.push(format!("{}={placeholder}", p.name)),
                    Location::Header => headers.push((p.name, placeholder)),
                    Location::Cookie => {}
                }
            }
            // A `{name}` declared in another case uses that declaration's pool;
            // one the spec doesn't declare still needs a value, or the request
            // goes out with a literal `{name}`.
            for n in template_names(path) {
                if path_pools.iter().any(|(p, _)| p == n) {
                    continue;
                }
                let placeholder = match path_pools.iter().find(|(p, _)| p.eq_ignore_ascii_case(n)) {
                    Some((_, placeholder)) => placeholder.clone(),
                    None => {
                        let todo = Some("path parameter the spec does not declare".to_string());
                        let pool = d.add_pool(
                            &format!("{name}_{n}"),
                            PoolDraft { values: vec![Value::String("TODO".into())], todo },
                        );
                        format!("{{{{{pool}}}}}")
                    }
                };
                path_pools.push((n.to_string(), placeholder));
            }
            let mut url_path = fill_path(path, &path_pools);
            if !query.is_empty() {
                url_path.push('?');
                url_path.push_str(&query.join("&"));
            }

            let has_body = matches!(method, "post" | "put" | "patch");
            if let Some(media) = body_content_type(doc, ver, op).filter(|_| has_body) {
                headers.push(("Content-Type".to_string(), media));
            }
            let body = has_body.then(|| match body_example(doc, ver, op).map(json_text_parsed) {
                // redliner reads `{{` in a body as a placeholder (compact JSON
                // has it only inside strings); a pool value is sent verbatim.
                Some(v) if v.to_string().contains("{{") => {
                    let pool = d.add_pool(
                        &format!("{name}_body"),
                        PoolDraft { values: vec![Value::String(v.to_string())], todo: None },
                    );
                    format!("{{{{{pool}}}}}")
                }
                Some(v) => v.to_string(),
                None => {
                    d.notes.push(format!("{name}: no JSON request body example; body is {{}} (TODO)"));
                    "{}".to_string()
                }
            });
            let changes_state = method != "get" && method != "head";
            let reason = (changes_state && !opts.include_unsafe).then(|| format!("{upper} changes state"));
            if reason.is_some() {
                commented += 1;
            }
            d.scenarios.push(ScenarioDraft {
                name,
                request: RequestDraft::Rest { method: upper, path: url_path, headers, body },
                commented: reason,
            });
        }
        for method in ["options", "trace"] {
            if item.get(method).is_some() {
                d.notes.push(format!("{path}: {} skipped", method.to_ascii_uppercase()));
            }
        }
    }

    if d.scenarios.iter().all(|s| s.commented.is_some()) {
        return Err(ImportError::NoOperations(match commented {
            0 => match skipped.first() {
                None => "the spec has no usable operations".into(),
                Some(first) => format!(
                    "the spec has no usable operations; {} skipped, e.g. {first}{}",
                    skipped.len(),
                    match skipped.iter().any(|n| n.contains("external $ref")) {
                        true => "; bundle its external $refs into one file first (e.g. `redocly bundle`)",
                        false => "",
                    }
                ),
            },
            1 => "its only operation changes state; pass --include-unsafe to scaffold it".into(),
            n => format!("all {n} operations change state; pass --include-unsafe to scaffold them"),
        }));
    }
    Ok(d)
}

/// A string example that holds a JSON object or array, parsed; any other
/// value as is.
fn json_text_parsed(v: Value) -> Value {
    match v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
        Some(parsed) if parsed.is_object() || parsed.is_array() => parsed,
        _ => v,
    }
}

/// `template` with each `{param}` that has a pool replaced by its
/// placeholder, in one pass so a replacement is never re-scanned.
/// The `{name}`s in a path template, in order.
fn template_names(template: &str) -> Vec<&str> {
    template.split('{').skip(1).filter_map(|s| s.split_once('}').map(|(n, _)| n)).collect()
}

fn fill_path(template: &str, pools: &[(String, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let Some(j) = rest[i..].find('}') else { break };
        let name = &rest[i + 1..i + j];
        out.push_str(&rest[..i]);
        match pools.iter().find(|(n, _)| n == name) {
            Some((_, placeholder)) => out.push_str(placeholder),
            None => out.push_str(&rest[i..=i + j]),
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft::{render, Draft, RequestDraft, ScenarioDraft};
    use crate::testutil::{assert_contract, petstore2, petstore3};
    use crate::ImportError;
    use serde_json::json;

    fn opts(include_unsafe: bool) -> OpenapiOpts {
        OpenapiOpts { source: "a test".into(), spec_url: None, base_url: None, include_unsafe }
    }

    fn scenario<'a>(d: &'a Draft, name: &str) -> &'a ScenarioDraft {
        d.scenarios.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("no scenario {name}"))
    }

    /// (path, headers, body) of a REST scenario.
    fn rest<'a>(d: &'a Draft, name: &str) -> (&'a str, &'a [(String, String)], Option<&'a str>) {
        match &scenario(d, name).request {
            RequestDraft::Rest { path, headers, body, .. } => (path, headers, body.as_deref()),
            other => panic!("not rest: {other:?}"),
        }
    }

    fn pool(d: &Draft, name: &str) -> (serde_json::Value, Option<String>) {
        let p = &d.pools[name];
        (serde_json::Value::Array(p.values.clone()), p.todo.clone())
    }

    #[test]
    fn petstore3_scenarios_in_order() {
        let d = draft(&petstore3(), &opts(false)).unwrap();
        let names: Vec<&str> = d.scenarios.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["listPets", "createPet", "getPetById", "deletePet", "GET /pets/{petId}/photos"]);
        let commented: Vec<Option<&str>> = d.scenarios.iter().map(|s| s.commented.as_deref()).collect();
        assert_eq!(
            commented,
            [None, Some("POST changes state"), None, Some("DELETE changes state"), None]
        );
        assert_eq!(d.target_url, "https://api.pets.example.com/v1");
    }

    #[test]
    fn petstore3_paths_and_pools() {
        let d = draft(&petstore3(), &opts(false)).unwrap();
        assert_eq!(rest(&d, "listPets").0, "/pets?limit={{listPets_limit}}");
        assert_eq!(rest(&d, "getPetById").0, "/pets/{{getPetById_petId}}");
        assert_eq!(
            rest(&d, "GET /pets/{petId}/photos").0,
            "/pets/{{GET_pets_petId_photos_petId}}/photos?size={{GET_pets_petId_photos_size}}"
        );
        assert_eq!(
            rest(&d, "getPetById").1,
            [("X-Request-Id".to_string(), "{{getPetById_X_Request_Id}}".to_string())]
        );
        assert_eq!(pool(&d, "listPets_limit"), (json!([20]), None));
        assert_eq!(pool(&d, "getPetById_petId"), (json!([42]), None));
        assert_eq!(pool(&d, "getPetById_X_Request_Id"), (json!(["TODO"]), Some("string".into())));
        assert_eq!(pool(&d, "GET_pets_petId_photos_petId"), (json!([1]), Some("integer".into())));
        assert_eq!(pool(&d, "GET_pets_petId_photos_size"), (json!(["small", "large"]), None));
        assert_eq!(pool(&d, "deletePet_petId"), (json!([42]), None));
        assert!(!d.pools.keys().any(|k| k.starts_with("createPet")), "{:?}", d.pools.keys());
    }

    #[test]
    fn petstore3_notes() {
        let d = draft(&petstore3(), &opts(false)).unwrap();
        assert_eq!(
            d.notes,
            [
                "this API declares security schemes; set target.auth or pass --bearer-env",
                "GET /legacy: skipped — uses an external $ref (other.yaml#/components/parameters/X)",
                "/legacy: OPTIONS skipped",
                "getPetById: Authorization header parameter skipped; set target.auth or pass --bearer-env",
            ]
        );
    }

    #[test]
    fn bodies_only_for_post_put_patch() {
        let d = draft(&petstore3(), &opts(false)).unwrap();
        assert_eq!(rest(&d, "createPet").2, Some("{\"kind\":\"dog\",\"name\":\"Rex\"}"));
        for name in ["deletePet", "listPets", "getPetById", "GET /pets/{petId}/photos"] {
            assert_eq!(rest(&d, name).2, None, "{name}");
        }
    }

    #[test]
    fn include_unsafe_makes_them_live() {
        let d = draft(&petstore3(), &opts(true)).unwrap();
        assert!(d.scenarios.iter().all(|s| s.commented.is_none()));
    }

    #[test]
    fn duplicate_operation_ids_are_suffixed() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/a": {"get": {"operationId": "x"}},
            "/b": {"get": {"operationId": "x"}},
        }});
        let d = draft(&doc, &opts(false)).unwrap();
        let names: Vec<&str> = d.scenarios.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["x", "x_2"]);
    }

    #[test]
    fn all_unsafe_without_flag_is_an_error() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/a": {"post": {"operationId": "make"}},
        }});
        match draft(&doc, &opts(false)) {
            Err(ImportError::NoOperations(m)) => assert!(m.contains("--include-unsafe"), "{m}"),
            other => panic!("expected NoOperations, got {other:?}"),
        }
    }

    #[test]
    fn swagger2_draft() {
        let d = draft(&petstore2(), &opts(false)).unwrap();
        assert_eq!(d.target_url, "https://pets.example.com/api");
        let names: Vec<&str> = d.scenarios.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["findPets", "addPet", "getPet"]);
        assert_eq!(rest(&d, "findPets").0, "/pets?status={{findPets_status}}");
        assert_eq!(pool(&d, "findPets_status"), (json!(["available", "sold"]), None));
        assert_eq!(rest(&d, "getPet").0, "/pets/{{getPet_petId}}");
        assert_eq!(pool(&d, "getPet_petId"), (json!([7]), None));
        assert_eq!(scenario(&d, "addPet").commented.as_deref(), Some("POST changes state"));
        assert_eq!(rest(&d, "addPet").2, Some("{\"name\":\"Rex\"}"));
    }

    #[test]
    fn openapi_drafts_meet_the_contract() {
        let count = |doc: &serde_json::Value, unsafe_: bool| {
            assert_contract(&render(&draft(doc, &opts(unsafe_)).unwrap())).scenarios.len()
        };
        assert_eq!(count(&petstore3(), false), 3);
        assert_eq!(count(&petstore3(), true), 5);
        assert_eq!(count(&petstore2(), false), 2);
    }

    #[test]
    fn a_base_urls_query_and_fragment_are_dropped_with_a_note() {
        // redliner rejects a rest target.url that has either.
        let doc = |server: &str| {
            json!({"openapi": "3.0.0", "servers": [{"url": server}], "paths": {"/ping": {"get": {"operationId": "ping"}}}})
        };
        let note = "the base URL's query string or fragment was not written (target.url cannot carry one); \
                    add its query parameters to each scenario's path"
            .to_string();
        let cases = [
            ("https://api.example.com/v1/?api_key=S3CRET#anch0r", None, "https://api.example.com/v1"),
            ("https://api.example.com#anch0r", None, "https://api.example.com"),
            ("http://unused", Some("http://h/api?api_key=S3CRET"), "http://h/api"),
        ];
        for (server, base, want) in cases {
            let o = OpenapiOpts { base_url: base.map(String::from), ..opts(false) };
            let d = draft(&doc(server), &o).unwrap();
            let yaml = render(&d);
            assert_eq!(assert_contract(&yaml).target.url, want);
            assert!(!yaml.contains("S3CRET") && !yaml.contains("anch0r"), "{yaml}");
            assert!(d.notes.contains(&note), "{:?}", d.notes);
        }
        let d = draft(&doc("https://api.example.com/v1"), &opts(false)).unwrap();
        assert!(!d.notes.contains(&note), "{:?}", d.notes);
    }

    #[test]
    fn body_examples_containing_braces_are_sent_verbatim() {
        let example = json!({"html": "<p>Hello {{name}}</p>"});
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {"/templates": {"post": {
            "operationId": "createTemplate",
            "requestBody": {"content": {"application/json": {"example": example}}}
        }}}});
        let cfg = assert_contract(&render(&draft(&doc, &opts(true)).unwrap()));
        let pools = redliner::data::build_pools(&cfg.data).unwrap();
        let mut rng = <rand_chacha::ChaCha8Rng as rand::SeedableRng>::seed_from_u64(1);
        let sent = redliner::data::render_string(&cfg.scenarios[0].request.body, &pools, &mut rng).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&sent).unwrap(), example);
    }

    #[test]
    fn empty_operation_ids_fall_back_to_method_and_path() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/a": {"get": {"operationId": ""}}, "/b": {"get": {"operationId": "  "}}
        }});
        let d = draft(&doc, &opts(false)).unwrap();
        let names: Vec<&str> = d.scenarios.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["GET /a", "GET /b"]);
        assert_contract(&render(&d));
    }

    #[test]
    fn undeclared_path_parameters_get_a_todo_pool() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/pets/{petId}/toys/{toyId}": {"get": {"operationId": "getToy", "parameters": [
                {"name": "toyId", "in": "path", "required": true, "schema": {"type": "integer", "example": 7}}
            ]}}
        }});
        let d = draft(&doc, &opts(false)).unwrap();
        assert_eq!(rest(&d, "getToy").0, "/pets/{{getToy_petId}}/toys/{{getToy_toyId}}");
        assert_eq!(
            d.pools["getToy_petId"],
            PoolDraft { values: vec![json!("TODO")], todo: Some("path parameter the spec does not declare".into()) }
        );
        assert_contract(&render(&d));
    }

    #[test]
    fn a_spec_of_external_path_items_says_to_bundle_it() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/pets": {"$ref": "paths/pets.yaml"}, "/toys": {"$ref": "paths/toys.yaml"}
        }});
        let Err(ImportError::NoOperations(msg)) = draft(&doc, &opts(false)) else { panic!("expected NoOperations") };
        assert!(msg.contains("2 skipped"), "{msg}");
        assert!(msg.contains("/pets: skipped — its path item uses an external $ref (paths/pets.yaml)"), "{msg}");
        assert!(msg.contains("bundle"), "{msg}");
    }

    #[test]
    fn a_path_parameter_declared_in_another_case_keeps_its_example() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/pets/{petId}": {"get": {"operationId": "getPet", "parameters": [
                {"name": "PetId", "in": "path", "required": true, "schema": {"example": 42}}
            ]}}
        }});
        let d = draft(&doc, &opts(false)).unwrap();
        assert_eq!(rest(&d, "getPet").0, "/pets/{{getPet_PetId}}");
        assert_eq!(d.pools.keys().collect::<Vec<_>>(), ["getPet_PetId"]);
        assert_eq!(pool(&d, "getPet_PetId"), (json!([42]), None));
    }

    #[test]
    fn json_bodies_get_their_media_type_and_string_examples_are_parsed() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {
            "/a": {"post": {"operationId": "a", "requestBody": {"content": {
                "application/vnd.api+json": {"example": "{\"data\": {\"type\": \"pets\"}}"}}}}},
            "/b": {"post": {"operationId": "b", "requestBody": {"content": {
                "application/json": {"example": "plain text"}}}}}
        }});
        let d = draft(&doc, &opts(true)).unwrap();
        let (_, headers, body) = rest(&d, "a");
        assert_eq!(headers, [("Content-Type".to_string(), "application/vnd.api+json".to_string())]);
        assert_eq!(body, Some("{\"data\":{\"type\":\"pets\"}}"));
        // A string that isn't a JSON object or array is the example itself.
        let (_, headers, body) = rest(&d, "b");
        assert!(headers.is_empty());
        assert_eq!(body, Some("\"plain text\""));
        assert_contract(&render(&d));
    }

    #[test]
    fn path_and_operation_servers_are_noted() {
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "https://api.example.com/v1"}], "paths": {
            "/pets": {"get": {"operationId": "findPets"}},
            "/files": {"servers": [{"url": "https://u:p@files.example.com?k=s"}], "get": {"operationId": "listFiles"}},
            "/search": {"servers": [{"url": "https://x.example.com"}], "get": {
                "operationId": "search", "servers": [{"url": "/search-api"}]
            }}
        }});
        let d = draft(&doc, &opts(false)).unwrap();
        assert_eq!(
            d.notes,
            [
                "listFiles: the spec gives it its own server (https://files.example.com); the draft sends it to target.url",
                "search: the spec gives it its own server (/search-api); the draft sends it to target.url",
            ]
        );
    }

    #[test]
    fn array_and_object_parameter_examples_are_marked_todo() {
        // Their wire form depends on the parameter's style; JSON text is not it.
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {"/a/{ids}": {"get": {
            "operationId": "a", "parameters": [
                {"name": "tags", "in": "query", "required": true, "example": ["red", "blue"]},
                {"name": "filter", "in": "query", "required": true, "explode": false, "example": {"name": "x"}},
                {"name": "ids", "in": "path", "required": true, "schema": {"example": [1, 2]}}
            ]
        }}}});
        let d = draft(&doc, &opts(false)).unwrap();
        assert_eq!(
            pool(&d, "a_tags"),
            (json!(["red"]), Some("array parameter (style: form, explode: true); only its first element is sent".into()))
        );
        assert_eq!(
            pool(&d, "a_filter"),
            (json!([{"name": "x"}]), Some("object parameter (style: form, explode: false); sent as JSON".into()))
        );
        assert_eq!(
            pool(&d, "a_ids"),
            (json!([1]), Some("array parameter (style: simple, explode: false); only its first element is sent".into()))
        );
        let sw2 = json!({"swagger": "2.0", "host": "h", "paths": {"/b": {"get": {"operationId": "b", "parameters": [
            {"name": "tags", "in": "query", "required": true, "type": "array", "x-example": ["red", "blue"]}
        ]}}}});
        let d = draft(&sw2, &opts(false)).unwrap();
        assert_eq!(
            pool(&d, "b_tags"),
            (json!(["red"]), Some("array parameter (collectionFormat: csv); only its first element is sent".into()))
        );
    }

    #[test]
    fn accept_and_content_type_header_parameters_are_ignored() {
        // OpenAPI 3: header parameters named Accept or Content-Type SHALL be ignored.
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {"/a": {"get": {
            "operationId": "a", "parameters": [
                {"name": "Accept", "in": "header", "required": true, "schema": {"type": "string"}},
                {"name": "content-type", "in": "header", "required": true, "schema": {"type": "string"}},
                {"name": "X-Trace", "in": "header", "required": true, "schema": {"type": "string", "example": "t"}}
            ]
        }}}});
        let d = draft(&doc, &opts(false)).unwrap();
        let names: Vec<&str> = rest(&d, "a").1.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["X-Trace"]);
        assert_eq!(d.pools.keys().collect::<Vec<_>>(), ["a_X_Trace"]);
    }

    #[test]
    fn header_parameters_that_are_not_http_header_names_are_skipped() {
        // redliner rejects such a header, so the draft would not load.
        let doc = json!({"openapi": "3.0.0", "servers": [{"url": "http://h"}], "paths": {"/a": {"get": {
            "operationId": "a", "parameters": [
                {"name": "X Trace", "in": "header", "required": true, "schema": {"type": "string"}},
                {"name": "X-Ok", "in": "header", "required": true, "schema": {"type": "string"}}
            ]
        }}}});
        let d = draft(&doc, &opts(false)).unwrap();
        let names: Vec<&str> = rest(&d, "a").1.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["X-Ok"]);
        assert!(
            d.notes.contains(&"a: header parameter \"X Trace\" skipped: not a valid HTTP header name".to_string()),
            "{:?}",
            d.notes
        );
        crate::testutil::assert_contract(&crate::draft::render(&d));
    }
}
