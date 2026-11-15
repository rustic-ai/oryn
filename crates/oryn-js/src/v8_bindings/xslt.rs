//! XSLTProcessor keeps imported nodes/parameters in traced V8 fields, never raw DOM pointers.
use super::*;

#[derive(Default)]
struct Resources(Vec<(String, String, String)>);
fn native_transform(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    style: &str,
    source: Option<&str>,
    parameters: &[(String, String, String)],
    url: &str,
    resources: Resources,
) -> Result<crate::platform::XsltResult, V8BindingError> {
    let request = crate::platform::XsltRequest {
        style: style.into(),
        source: source.map(str::to_owned),
        parameters: parameters.to_vec(),
        url: url.into(),
        resources: resources.0,
    };
    let reply = xhr_sync::request(
        scope,
        state,
        PlatformHostRequest::XsltTransform { request },
        Some(std::time::Instant::now() + std::time::Duration::from_secs(12)),
        |value| matches!(value, PlatformHostResult::XsltTransformed { .. }),
    )?;
    let PlatformHostResult::XsltTransformed { transform: result } = reply else {
        return Err(failure("invalid helper response"));
    };
    Ok(result)
}
fn failure(message: &str) -> V8BindingError {
    V8BindingError::Unsupported {
        interface: "XSLTProcessor".into(),
        member: message.into(),
    }
}
fn own_index(
    scope: &mut v8::PinScope,
    array: v8::Local<v8::Array>,
    index: u32,
    value: v8::Local<v8::Value>,
) -> Result<(), V8BindingError> {
    let key = v8::String::new(scope, &index.to_string())
        .ok_or(V8BindingError::Allocation("XSLT private index"))?;
    if array.create_data_property(scope, key.into(), value) != Some(true) {
        return Err(V8BindingError::Allocation("XSLT private value"));
    }
    Ok(())
}
fn storage<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
) -> Result<v8::Local<'s, v8::Array>, V8BindingError> {
    let brand = object.internal_field_count() >= 6
        && object
            .get_internal_field(scope, 5)
            .and_then(|field| v8::Local::<v8::Value>::try_from(field).ok())
            .is_some_and(|value| {
                value.is_string() && value.to_rust_string_lossy(scope) == "XSLTProcessor"
            });
    if !brand {
        return Err(failure("TypeError: incompatible receiver"));
    }
    if let Some(value) = object
        .get_internal_field(scope, 4)
        .and_then(|field| v8::Local::<v8::Value>::try_from(field).ok())
        .and_then(|value| value.try_cast::<v8::Array>().ok())
    {
        return Ok(value);
    }
    let data = v8::Array::new(scope, 2);
    let empty = v8::null(scope);
    own_index(scope, data, 0, empty.into())?;
    let params = v8::Array::new(scope, 0);
    own_index(scope, data, 1, params.into())?;
    object.set_internal_field(4, data.into());
    Ok(data)
}
fn parameters(
    scope: &mut v8::PinScope,
    data: v8::Local<v8::Array>,
) -> Result<Vec<(String, String, String)>, V8BindingError> {
    let entries = data
        .get_index(scope, 1)
        .and_then(|v| v.try_cast::<v8::Array>().ok())
        .ok_or_else(|| failure("parameter storage"))?;
    let mut values = Vec::new();
    for index in 0..entries.length() {
        let entry = entries
            .get_index(scope, index)
            .and_then(|v| v.try_cast::<v8::Array>().ok())
            .ok_or_else(|| failure("parameter entry"))?;
        let mut text = |index| {
            let value = entry
                .get_index(scope, index)
                .and_then(|value| value.try_cast::<v8::String>().ok())
                .ok_or_else(|| failure("parameter value"))?;
            rust_string_preserving_utf16(scope, value)
        };
        values.push((text(0)?, text(1)?, text(2)?));
    }
    Ok(values)
}
fn store_parameters(
    scope: &mut v8::PinScope,
    data: v8::Local<v8::Array>,
    values: &[(String, String, String)],
) -> Result<(), V8BindingError> {
    let array = v8::Array::new(scope, values.len() as i32);
    for (index, (ns, name, value)) in values.iter().enumerate() {
        let entry = v8::Array::new(scope, 3);
        for (slot, text) in [ns, name, value].into_iter().enumerate() {
            let text = v8_string(scope, text)?;
            own_index(scope, entry, slot as u32, text)?;
        }
        own_index(scope, array, index as u32, entry.into())?;
    }
    own_index(scope, data, 1, array.into())?;
    Ok(())
}
pub(super) fn operation<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &Rc<V8BindingState>,
    object: v8::Local<'s, v8::Object>,
    member: &str,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<Option<v8::Local<'s, v8::Value>>, V8BindingError> {
    let data = storage(scope, object)?;
    match member {
        "reset" => {
            let null = v8::null(scope);
            own_index(scope, data, 0, null.into())?;
            store_parameters(scope, data, &[])?;
            return Ok(None);
        }
        "clearParameters" => {
            store_parameters(scope, data, &[])?;
            return Ok(None);
        }
        "setParameter" | "getParameter" | "removeParameter" => {
            if args.length() < if member == "setParameter" { 3 } else { 2 } {
                return Err(failure("TypeError: missing parameter arguments"));
            }
            let ns = if args.get(0).is_null_or_undefined() {
                String::new()
            } else {
                required_string(scope, args, 0)?
            };
            let name = required_string(scope, args, 1)?;
            let value = if member == "setParameter" {
                Some(required_string(scope, args, 2)?)
            } else {
                None
            };
            // Conversions may call authored code, so read storage after conversion.
            let mut values = parameters(scope, data)?;
            let index = values.iter().position(|(n, l, _)| n == &ns && l == &name);
            if member == "getParameter" {
                return Ok(Some(match index {
                    Some(index) => v8_string(scope, &values[index].2)?,
                    None => v8::null(scope).into(),
                }));
            }
            if let Some(index) = index {
                values.remove(index);
            }
            if let Some(value) = value {
                if values.len() >= 1024 {
                    return Err(failure("parameter limit exceeded"));
                }
                values.push((ns, name, value));
            }
            store_parameters(scope, data, &values)?;
            return Ok(None);
        }
        "importStylesheet" => {
            let (owner, node) = node_identity::argument(scope, args.get(0))?
                .ok_or_else(|| failure("TypeError: stylesheet must be a Node"))?;
            let stylesheet = template_links::serialize_xml(scope, &owner, node)?;
            let base = stylesheet_base(&owner, node)?;
            let resources = dependencies(scope, state, &stylesheet, &base)?;
            if !native_transform(scope, state, &stylesheet, None, &[], &base, resources)?.valid {
                return Err(failure(
                    "InvalidStateError: invalid or externally dependent stylesheet",
                ));
            }
            // Retain the stylesheet DOM strongly and serialize afresh for each transform.
            own_index(scope, data, 0, args.get(0))?;
            return Ok(None);
        }
        "transformToFragment" | "transformToDocument" => {}
        _ => return Err(failure("unknown operation")),
    }
    let stylesheet_node = data
        .get_index(scope, 0)
        .ok_or_else(|| failure("stylesheet storage"))?;
    if stylesheet_node.is_null() {
        return Ok(Some(v8::null(scope).into()));
    }
    let (stylesheet_owner, stylesheet_node) = node_identity::argument(scope, stylesheet_node)?
        .ok_or_else(|| failure("retired stylesheet"))?;
    let (source_owner, source_node) = node_identity::argument(scope, args.get(0))?
        .ok_or_else(|| failure("TypeError: source must be a Node"))?;
    let destination = if member == "transformToFragment" {
        let (owner, node) = node_identity::argument(scope, args.get(1))?
            .ok_or_else(|| failure("TypeError: output must be a Document"))?;
        if !matches!(
            owner.dom.borrow().arena().get(node)?.kind,
            NodeKind::Document
        ) {
            return Err(failure("TypeError: output must be a Document"));
        }
        Some((owner, node))
    } else {
        None
    };
    let stylesheet = template_links::serialize_xml(scope, &stylesheet_owner, stylesheet_node)?;
    let source = template_links::serialize_xml(scope, &source_owner, source_node)?;
    let params = parameters(scope, data)?;
    let base = stylesheet_base(&stylesheet_owner, stylesheet_node)?;
    let resources = dependencies(scope, state, &stylesheet, &base)?;
    let Some((output, kind)) = native_transform(
        scope,
        state,
        &stylesheet,
        Some(&source),
        &params,
        &base,
        resources,
    )?
    .output
    else {
        return Ok(Some(v8::null(scope).into()));
    };
    if let Some((owner, document)) = destination {
        let fragment = {
            let mut dom = owner.dom.borrow_mut();
            let fragment = dom.create_fragment();
            dom.set_node_document(fragment, document)?;
            if kind == 2 {
                if !output.is_empty() {
                    let text = dom.create_text(output);
                    dom.append_child(fragment, text)?;
                }
            } else if kind == 1 {
                dom.set_inner_html_with_context(fragment, &output, "body")?;
            } else {
                // XML fragment results may contain multiple roots or only text.
                let output = output.trim_start();
                let output = if output.starts_with("<?xml") {
                    output.split_once("?>").map_or(output, |(_, body)| body)
                } else {
                    output
                };
                let parsed = oryn_dom::xml::parse(
                    &format!("<oryn-xslt-fragment>{output}</oryn-xslt-fragment>"),
                    "application/xml",
                );
                if !parsed.errors.is_empty() {
                    return Err(failure("invalid XML output"));
                }
                let root = parsed
                    .dom
                    .get(parsed.document)?
                    .children
                    .iter()
                    .find(|id| {
                        parsed
                            .dom
                            .get(**id)
                            .is_ok_and(|n| matches!(n.kind, NodeKind::Element { .. }))
                    })
                    .copied()
                    .ok_or_else(|| failure("invalid XML output"))?;
                for child in parsed.dom.get(root)?.children.clone() {
                    let child = dom.import_subtree(&parsed.dom, child)?;
                    dom.append_child(fragment, child)?;
                }
            }
            dom.set_node_document(fragment, document)?;
            for node in dom.arena().descendants_inclusive(fragment)? {
                let record = dom.arena_mut().get_mut(node)?;
                // XSLT-created script elements are executable when subsequently connected.
                // The ordinary insertion pipeline retains CSP/resource/owner checks.
                record.script_already_started = false;
                record.script_parser_document = None;
                record.parser_open_document = None;
            }
            fragment
        };
        custom_elements::initialize_fragment_registry(&owner, fragment, document)?;
        return Ok(Some(wrap_node(scope, &owner, fragment)?.into()));
    }
    let mime = if kind == 1 {
        "text/html"
    } else if kind == 2 {
        "text/plain"
    } else {
        "application/xml"
    };
    let mut parsed = match kind {
        1 => oryn_dom::html::parse_inert_dom_string(&output),
        2 => oryn_dom::html::parse_text_document(&output, mime),
        _ => oryn_dom::xml::parse(&output, mime),
    };
    let source_url = {
        let dom = source_owner.dom.borrow();
        let document = dom
            .arena()
            .node_document(source_node)?
            .unwrap_or(source_owner.document_root());
        dom.arena()
            .get(document)?
            .document_metadata
            .as_ref()
            .and_then(|metadata| metadata.url.clone())
    };
    if let Some(metadata) = parsed
        .dom
        .get_mut(parsed.document)?
        .document_metadata
        .as_mut()
    {
        metadata.url = source_url;
    }
    let document = state
        .dom
        .borrow_mut()
        .import_subtree(&parsed.dom, parsed.document)?;
    state.derive_document_provenance(state.document_root(), document)?;
    Ok(Some(wrap_node(scope, state, document)?.into()))
}

fn stylesheet_base(owner: &V8BindingState, node: NodeId) -> Result<String, V8BindingError> {
    let dom = owner.dom.borrow();
    let document = dom
        .arena()
        .node_document(node)?
        .unwrap_or(owner.document_root());
    let mut base = Url::parse(
        &dom.arena()
            .get(document)?
            .document_metadata
            .as_ref()
            .and_then(|m| m.url.clone())
            .unwrap_or(owner.request_initiator_url()?),
    )
    .map_err(|_| failure("invalid stylesheet base"))?;
    // The serialized selected element keeps its own xml:base. Fold only its
    // omitted ancestors here, before libxslt resolves the selected root's base.
    let mut ancestors = Vec::new();
    let mut parent = dom.arena().get(node)?.parent;
    while let Some(node) = parent {
        ancestors.push(node);
        parent = dom.arena().get(node)?.parent;
    }
    for node in ancestors.into_iter().rev() {
        if matches!(dom.arena().get(node)?.kind, NodeKind::Element { .. })
            && let Some(value) =
                dom.attribute_ns(node, Some("http://www.w3.org/XML/1998/namespace"), "base")?
        {
            base = base
                .join(value)
                .map_err(|_| failure("invalid ancestor xml:base"))?;
        }
    }
    Ok(base.to_string())
}

fn load_stylesheet(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    url: &str,
    deadline: std::time::Instant,
) -> Result<(String, String), V8BindingError> {
    let request = crate::platform::PlatformHttpRequest {
        upgrade_mixed_image: false,
        fetch: Some(crate::platform::FetchOptions {
            keepalive: false,
            privileged_range: false,
            cache: Default::default(),
            mode: "same-origin".into(),
            redirect: "follow".into(),
            integrity: String::new(),
        }),
        use_cors_preflight: false,
        method: "GET".into(),
        url: url.into(),
        headers: vec![(
            "accept".into(),
            "application/xslt+xml,application/xml,text/xml".into(),
        )],
        body: Vec::new(),
        credentials: "same-origin".into(),
        initiator_url: Some(state.request_initiator_url()?),
        referrer_policy: Some(state.document_referrer_policy()),
    };
    let response = xhr_sync::fetch_request(
        scope,
        state,
        PlatformHostRequest::XsltStart { request },
        Some(deadline),
        4 * 1024 * 1024,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(failure("stylesheet HTTP failure"));
    }
    let content_type = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str());
    let (source, _) = oryn_net::decode_resource_text(
        &response.body,
        content_type,
        oryn_net::TextResourceKind::Xml,
    );
    Ok((response.url, source))
}
fn dependencies(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    source: &str,
    base: &str,
) -> Result<Resources, V8BindingError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut resources = Resources::default();
    let mut pending = vec![(source.to_string(), base.to_string())];
    let mut seen = std::collections::BTreeSet::from([base.to_string()]);
    let mut bytes = source.len();
    while let Some((source, base)) = pending.pop() {
        let parsed = oryn_dom::xml::parse(&source, "application/xml");
        if !parsed.errors.is_empty() {
            return Err(failure("invalid stylesheet XML"));
        }
        let dom = parsed.into_runtime()?;
        let mut nodes = vec![(
            dom.document(),
            Url::parse(&base).map_err(|_| failure("invalid stylesheet base URL"))?,
        )];
        while let Some((node, mut base)) = nodes.pop() {
            let record = dom.arena().get(node)?;
            if matches!(record.kind, NodeKind::Element { .. })
                && let Some(value) =
                    dom.attribute_ns(node, Some("http://www.w3.org/XML/1998/namespace"), "base")?
            {
                base = base.join(value).map_err(|_| failure("invalid xml:base"))?;
            }
            nodes.extend(record.children.iter().map(|node| (*node, base.clone())));
            if !matches!(&record.kind,NodeKind::Element{name}if name.ns.as_ref()=="http://www.w3.org/1999/XSL/Transform" && matches!(name.local.as_ref(),"include"|"import"))
            {
                continue;
            }
            let href = dom
                .attribute_in_null_namespace(node, "href")?
                .ok_or_else(|| failure("stylesheet dependency has no href"))?;
            let url = base
                .join(href)
                .map_err(|_| failure("invalid stylesheet dependency URL"))?
                .to_string();
            if !seen.insert(url.clone()) {
                continue;
            }
            if seen.len() > 64 {
                return Err(failure("stylesheet dependency count exceeded"));
            }
            let (final_url, text) = load_stylesheet(scope, state, &url, deadline)?;
            bytes = bytes
                .checked_add(text.len())
                .filter(|bytes| *bytes <= 16 * 1024 * 1024)
                .ok_or_else(|| failure("stylesheet dependency bytes exceeded"))?;
            resources.0.push((url, final_url.clone(), text.clone()));
            pending.push((text, final_url));
        }
    }
    Ok(resources)
}

fn expression_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'$') || byte >= 0x80
}

/// String-literal first arguments of unprefixed `document()` calls in one
/// XPath expression. Computed arguments are not evaluated here.
fn document_literals(expression: &str, found: &mut Vec<String>) {
    let bytes = expression.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\'' || byte == b'"' {
            // A literal that is not a document() argument.
            let Some(length) = bytes[index + 1..].iter().position(|next| *next == byte) else {
                return;
            };
            index += length + 2;
            continue;
        }
        if !bytes[index..].starts_with(b"document")
            || (index > 0 && expression_name_byte(bytes[index - 1]))
        {
            index += 1;
            continue;
        }
        let mut cursor = index + "document".len();
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b'(') {
            index += "document".len();
            continue;
        }
        cursor += 1;
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        let Some(quote) = bytes
            .get(cursor)
            .copied()
            .filter(|quote| *quote == b'\'' || *quote == b'"')
        else {
            index = cursor;
            continue;
        };
        let start = cursor + 1;
        let Some(length) = bytes[start..].iter().position(|next| *next == quote) else {
            return;
        };
        let mut after = start + length + 1;
        while bytes.get(after).is_some_and(u8::is_ascii_whitespace) {
            after += 1;
        }
        if bytes
            .get(after)
            .is_some_and(|next| *next == b')' || *next == b',')
        {
            // Both quote bytes are ASCII, so these are character boundaries.
            found.push(expression[start..start + length].to_owned());
        }
        index = start + length + 1;
    }
}

/// Expressions inside the `{...}` parts of an attribute value template.
fn template_expressions(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut expressions = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'{' {
            index += 1;
            continue;
        }
        if bytes.get(index + 1) == Some(&b'{') {
            index += 2;
            continue;
        }
        let start = index + 1;
        let mut quote: Option<u8> = None;
        let mut end = start;
        while end < bytes.len() {
            let byte = bytes[end];
            match quote {
                Some(open) if byte == open => quote = None,
                Some(_) => {}
                None if byte == b'\'' || byte == b'"' => quote = Some(byte),
                None if byte == b'}' => break,
                None => {}
            }
            end += 1;
        }
        if end == bytes.len() {
            break;
        }
        expressions.push(&value[start..end]);
        index = end + 1;
    }
    expressions
}

/// Absolute URLs that one stylesheet module names as string-literal
/// `document()` arguments. The transform helper has no network authority and
/// answers every `document()` call with the empty node set, so these loads
/// never happen; this list only lets the embedder report the ones that the
/// document's policy forbids. A call whose template is never instantiated is
/// still listed, and a computed argument is not.
fn document_function_targets(
    source: &str,
    base: &str,
    targets: &mut Vec<String>,
) -> Result<(), V8BindingError> {
    let parsed = oryn_dom::xml::parse(source, "application/xml");
    if !parsed.errors.is_empty() {
        return Ok(());
    }
    let Ok(base) = Url::parse(base) else {
        return Ok(());
    };
    let dom = parsed.into_runtime()?;
    let mut nodes = vec![(dom.document(), base)];
    while let Some((node, mut base)) = nodes.pop() {
        let record = dom.arena().get(node)?;
        let NodeKind::Element { name } = &record.kind else {
            nodes.extend(record.children.iter().map(|node| (*node, base.clone())));
            continue;
        };
        if let Some(value) =
            dom.attribute_ns(node, Some("http://www.w3.org/XML/1998/namespace"), "base")?
        {
            let Ok(joined) = base.join(value) else {
                continue;
            };
            base = joined;
        }
        nodes.extend(record.children.iter().map(|node| (*node, base.clone())));
        let instruction = name.ns.as_ref() == "http://www.w3.org/1999/XSL/Transform";
        let mut literals = Vec::new();
        for (attribute, value) in record.attributes.iter() {
            if instruction && matches!(attribute.as_str(), "select" | "test" | "use" | "value") {
                document_literals(value, &mut literals);
            } else {
                for expression in template_expressions(value) {
                    document_literals(expression, &mut literals);
                }
            }
        }
        for literal in literals {
            // document('') is the stylesheet itself, not another load.
            if literal.is_empty() {
                continue;
            }
            let Ok(mut url) = base.join(&literal) else {
                continue;
            };
            url.set_fragment(None);
            let url = url.to_string();
            if targets.len() < 64 && !targets.contains(&url) {
                targets.push(url);
            }
        }
    }
    Ok(())
}

/// Called at native XML parser completion, before readiness. PI resources use
/// the same document-owned XSLT request path as processor dependencies.
/// `document_targets` receives the `document()` URLs named by the loaded
/// stylesheet modules, also when the transform itself then fails.
pub fn transform_document(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    document_targets: &mut Vec<String>,
) -> Result<Option<(String, i32)>, V8BindingError> {
    let document = state.document_root();
    let sheet = oryn_dom::document_xslt_stylesheet(state.dom.borrow().arena(), document)?;
    let Some(sheet) = sheet else {
        return Ok(None);
    };
    let base = state.native_document_base_url(true)?;
    let url = Url::parse(&base)
        .and_then(|base| base.join(&sheet.href))
        .map_err(|_| failure("invalid XSLT PI URL"))?;
    let (base, stylesheet) = load_stylesheet(
        scope,
        state,
        url.as_str(),
        std::time::Instant::now() + std::time::Duration::from_secs(10),
    )?;
    let resources = dependencies(scope, state, &stylesheet, &base)?;
    // Reporting input only: a module that cannot be scanned names no target
    // and must not turn a usable stylesheet into a failed transform.
    let _ = document_function_targets(&stylesheet, &base, document_targets);
    for (_, final_url, text) in &resources.0 {
        let _ = document_function_targets(text, final_url, document_targets);
    }
    let source = template_links::serialize_xml(scope, state, document)?;
    native_transform(
        scope,
        state,
        &stylesheet,
        Some(&source),
        &[],
        &base,
        resources,
    )?
    .output
    .map(Some)
    .ok_or_else(|| failure("XSLT PI transform failed"))
}

#[cfg(test)]
mod document_target_tests {
    use super::{document_function_targets, document_literals, template_expressions};

    #[test]
    fn literal_document_arguments_are_found() {
        let mut found = Vec::new();
        document_literals(
            "document('/a.xml')//foo | document ( \"b.xml\" , /)/x | my:document('c') | \
             documents('d') | 'document(\"e\")' | document($name) | document('f'",
            &mut found,
        );
        assert_eq!(found, ["/a.xml", "b.xml"]);
    }

    #[test]
    fn attribute_value_templates_expose_only_braced_expressions() {
        assert_eq!(
            template_expressions("a{{b}}{document('}')}c{d"),
            ["document('}')"]
        );
    }

    #[test]
    fn stylesheet_targets_resolve_against_the_module_base() {
        let mut targets = Vec::new();
        document_function_targets(
            r#"<xsl:stylesheet version="1.0" xmlns:xsl="http://www.w3.org/1999/XSL/Transform">
  <xsl:template match="/">
    <xsl:value-of select="document('/support/empty.xml')//foo"/>
    <a href="{document('other.xml#part')/x}" title="document('plain.xml')"/>
    <xsl:value-of select="document('')/x"/>
    <xsl:value-of select="document('/support/empty.xml')/y"/>
  </xsl:template>
</xsl:stylesheet>"#,
            "https://example.test/xslt/sheet.xsl",
            &mut targets,
        )
        .unwrap();
        targets.sort();
        assert_eq!(
            targets,
            [
                "https://example.test/support/empty.xml",
                "https://example.test/xslt/other.xml"
            ]
        );
    }
}
