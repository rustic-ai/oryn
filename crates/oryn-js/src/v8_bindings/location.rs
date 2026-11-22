//! Location URL components and navigation requests owned by the native realm.
use super::*;
#[path = "location_cross_origin.rs"]
mod cross_origin;

type Result<T> = std::result::Result<T, V8BindingError>;

pub(super) fn configure(scope: &mut v8::PinScope, instance: v8::Local<v8::ObjectTemplate>) {
    instance.set_immutable_proto();
    crate::v8_context_bridge::set_location_structural_semantics(scope, instance);
    instance.set_named_property_handler(
        v8::NamedPropertyHandlerConfiguration::new().getter(named_getter),
    );
    cross_origin::configure(scope, instance);
}
fn named_getter(
    _scope: &mut v8::PinScope,
    _name: v8::Local<v8::Name>,
    _args: v8::PropertyCallbackArguments,
    _rv: v8::ReturnValue,
) -> v8::Intercepted {
    v8::Intercepted::kNo
}
fn error(member: &str) -> V8BindingError {
    V8BindingError::Unsupported {
        interface: "Location".into(),
        member: member.into(),
    }
}
fn check(scope: &mut v8::PinScope, state: &V8BindingState) -> Result<()> {
    let global = state
        .global_object
        .to_local(scope)
        .ok_or_else(|| error("SecurityError"))?;
    let target = global
        .get_creation_context(scope)
        .ok_or_else(|| error("SecurityError"))?;
    let entry = scope.get_entered_or_microtask_context();
    if entry
        .get_security_token(scope)
        .strict_equals(target.get_security_token(scope))
    {
        Ok(())
    } else {
        Err(error("SecurityError"))
    }
}
fn brand(state: &V8BindingState, id: u64) -> Result<()> {
    if matches!(
        &*platform_object(state, id)?,
        PlatformObjectRecord::Location
    ) {
        Ok(())
    } else {
        Err(error("TypeError"))
    }
}
pub(super) fn object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &V8BindingState,
) -> Result<v8::Local<'s, v8::Object>> {
    let id = if let Some(id) = state.location_object.get() {
        id
    } else {
        let id = register_platform_object(state, PlatformObjectRecord::Location);
        state.location_object.set(Some(id));
        id
    };
    let object = new_platform_object(scope, state, "Location", id)?;
    let global = state
        .global_object
        .to_local(scope)
        .ok_or_else(|| error("SecurityError"))?;
    let key = v8::String::new(scope, "oryn.location")
        .ok_or(V8BindingError::Allocation("Location root key"))?;
    let key = v8::Private::for_api(scope, Some(key));
    global
        .set_private(scope, key, object.into())
        .ok_or(V8BindingError::Allocation("Location root"))?;
    Ok(object)
}
pub(super) fn install(scope: &mut v8::PinScope, state: &V8BindingState) -> Result<()> {
    let object = object(scope, state)?;
    let name =
        v8::String::new(scope, "valueOf").ok_or(V8BindingError::Allocation("Location valueOf"))?;
    let ordinary = v8::Object::new(scope);
    let value = ordinary
        .get(scope, name.into())
        .ok_or(V8BindingError::Allocation("Object valueOf"))?;
    let immutable = || {
        v8::PropertyAttribute::READ_ONLY
            | v8::PropertyAttribute::DONT_DELETE
            | v8::PropertyAttribute::DONT_ENUM
    };
    object
        .define_own_property(scope, name.into(), value, immutable())
        .ok_or(V8BindingError::Allocation("Location valueOf property"))?;
    let key = v8::Symbol::get_to_primitive(scope);
    let value = v8::undefined(scope);
    object
        .define_own_property(scope, key.into(), value.into(), immutable())
        .ok_or(V8BindingError::Allocation("Location primitive property"))?;
    let member = GENERATED_INTERFACES
        .iter()
        .find(|i| i.name == "Window")
        .and_then(|i| i.members.iter().find(|m| m.name == "location"))
        .ok_or(V8BindingError::Allocation("Window.location metadata"))?;
    let global = state
        .global_object
        .to_local(scope)
        .ok_or_else(|| error("SecurityError"))?;
    // A context can receive a replacement Document. Window.location remains
    // unforgeable, so reinstall the same accessors, whose callbacks resolve the
    // current binding state. The private edge is traced with this Window.
    let key = v8::String::new(scope, "oryn.location.accessors")
        .ok_or(V8BindingError::Allocation("Window.location accessor key"))?;
    let key = v8::Private::for_api(scope, Some(key));
    let cached = global
        .get_private(scope, key)
        .ok_or(V8BindingError::JavaScriptException)?;
    let (getter, setter) = if cached.is_undefined() {
        let data = v8::Integer::new(scope, member.id.0 as i32);
        let getter = v8::FunctionTemplate::builder(generated_attribute_getter)
            .data(data.into())
            .length(0)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .get_function(scope)
            .ok_or(V8BindingError::Allocation("Window.location getter"))?;
        let setter = v8::FunctionTemplate::builder(generated_attribute_setter)
            .data(data.into())
            .length(1)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .get_function(scope)
            .ok_or(V8BindingError::Allocation("Window.location setter"))?;
        getter.set_name(v8::String::new(scope, "get location")
            .ok_or(V8BindingError::Allocation("Window.location getter name"))?);
        setter.set_name(v8::String::new(scope, "set location")
            .ok_or(V8BindingError::Allocation("Window.location setter name"))?);
        let pair = v8::Array::new_with_elements(scope, &[getter.into(), setter.into()]);
        if global.set_private(scope, key, pair.into()) != Some(true) {
            return Err(V8BindingError::JavaScriptException);
        }
        (getter, setter)
    } else {
        let pair = cached
            .try_cast::<v8::Array>()
            .map_err(|_| V8BindingError::Allocation("Window.location accessors"))?;
        let getter = pair
            .get_index(scope, 0)
            .and_then(|value| value.try_cast::<v8::Function>().ok())
            .ok_or(V8BindingError::Allocation("Window.location getter"))?;
        let setter = pair
            .get_index(scope, 1)
            .and_then(|value| value.try_cast::<v8::Function>().ok())
            .ok_or(V8BindingError::Allocation("Window.location setter"))?;
        (getter, setter)
    };
    let name = v8::String::new(scope, "location")
        .ok_or(V8BindingError::Allocation("Window.location name"))?;
    let mut descriptor = v8::PropertyDescriptor::new_from_get_set(getter.into(), setter.into());
    descriptor.set_configurable(false);
    descriptor.set_enumerable(true);
    if global.define_property(scope, name.into(), &descriptor) != Some(true) {
        return Err(V8BindingError::Allocation("Window.location property"));
    }
    Ok(())
}
pub(super) fn get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &V8BindingState,
    id: u64,
    member: &str,
) -> Result<v8::Local<'s, v8::Value>> {
    brand(state, id)?;
    if !state.execution_retired() {
        check(scope, state)?;
    }
    if member == "ancestorOrigins" {
        return location_ancestors::get(scope, state, id);
    }
    let url = if state.execution_retired() {
        Url::parse("about:blank").expect("static Location fallback")
    } else {
        committed_url(state)
    };
    let value = match member {
        "href" => url::quirks::href(&url),
        "origin" => return v8_string(scope, &url::quirks::origin(&url)),
        "protocol" => url::quirks::protocol(&url),
        "host" => url::quirks::host(&url),
        "hostname" => url::quirks::hostname(&url),
        "port" => url::quirks::port(&url),
        "pathname" => url::quirks::pathname(&url),
        "search" => url::quirks::search(&url),
        "hash" => url::quirks::hash(&url),
        _ => return Err(error("TypeError")),
    };
    v8_string(scope, value)
}
/// HTML: a Location object's url is its relevant Document's URL. A requested
/// cross-document navigation leaves that URL alone until the loader commits
/// the next Document; `location_url` already holds the requested target then
/// and is not what script may observe. Same-document navigations commit
/// through `commit_location`, which updates both.
fn committed_url(state: &V8BindingState) -> Url {
    let committed = state
        .dom
        .borrow()
        .arena()
        .get(state.document_root())
        .ok()
        .and_then(|document| document.document_metadata.as_ref())
        .and_then(|metadata| metadata.url.as_deref())
        .and_then(|url| Url::parse(url).ok());
    committed.unwrap_or_else(|| state.location_url.borrow().clone())
}
fn resolve(scope: &mut v8::PinScope, state: &V8BindingState, value: &str) -> Result<Url> {
    // URL parsing uses entry settings. A same-origin function from another
    // realm changes the incumbent navigation source, not this parsing base.
    let caller = scope
        .get_entered_or_microtask_context()
        .get_slot::<V8BindingState>();
    let source = caller.as_deref().unwrap_or(state);
    let base =
        Url::parse(&document_base_url(scope, source, true)?).map_err(|_| error("SyntaxError"))?;
    let encoding = hyperlinks::document_encoding(source, source.document_root())?;
    hyperlinks::parse(value, Some(&base), encoding).map_err(|_| error("SyntaxError"))
}
pub(super) fn navigate(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    url: Url,
    replace: bool,
    reload: bool,
) -> Result<()> {
    navigate_impl(scope, state, url, replace, reload, false)
}
pub(super) fn navigate_from_api(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    url: Url,
    replace: bool,
    reload: bool,
) -> Result<()> {
    navigate_impl(scope, state, url, replace, reload, true)
}
fn navigate_impl(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    url: Url,
    replace: bool,
    reload: bool,
    api_dispatched: bool,
) -> Result<()> {
    // URL conversion may execute author code and retire either document.
    // Never publish a navigation or speculative URL from a retired target.
    if state.execution_retired() || state.is_unloading() || state.navigation_discard_pending() {
        return Ok(());
    }
    let document = navigation_api::AdmissionDocument::capture(state);
    let caller = crate::v8_context_bridge::incumbent_slot::<V8BindingState>(scope);
    if caller
        .as_ref()
        .is_some_and(|caller| caller.execution_retired())
    {
        return Err(error("SecurityError"));
    }
    // HTML Location-object navigate replaces an unfinished target document
    // unless the incumbent source currently has transient user activation.
    // Freeze this before navigate callbacks; readyState=complete alone is not
    // the completely-loaded boundary (load listeners still run before it).
    let replace = replace
        || (!api_dispatched
            && !state.document_completely_loaded()
            && !caller
                .as_deref()
                .unwrap_or(state)
                .has_transient_user_activation());
    // Cross-origin javascript: navigation is discarded without running source.
    // The allowed href/replace operations themselves must not throw merely
    // because the URL has this scheme (the pinned cross-origin tests use it).
    if url.scheme() == "javascript" {
        let global = state
            .global_object
            .to_local(scope)
            .ok_or_else(|| error("SecurityError"))?;
        if !crate::v8_context_bridge::can_access_window(scope, global) {
            return Ok(());
        }
    }
    // Before the source is sealed: the default policy may replace the URL.
    let url = if url.scheme() == "javascript" {
        let initiator = caller.as_deref().unwrap_or(state);
        let Some(url) = javascript_url_pre_navigation(scope, initiator, url)? else {
            return Ok(());
        };
        // The default policy ran author code.
        if state.execution_retired() || state.is_unloading() || state.navigation_discard_pending() {
            return Ok(());
        }
        url
    } else {
        url
    };
    let backend = state.location_navigation_backend.borrow().clone();
    let script_authority = if let Some(backend) = backend {
        let source = caller.as_deref().ok_or_else(|| error("SecurityError"))?;
        let target = state.native_worker_creator()?;
        // A same-origin auxiliary can expose its real Location object to its
        // opener. Authorize on the incumbent source's endpoint, not on the
        // destination endpoint with a creator belonging to another page.
        let source_backend = source
            .location_navigation_backend
            .borrow()
            .clone()
            .ok_or_else(|| error("SecurityError"))?;
        let authority = if let Some(page) = backend.target_page() {
            source_backend.authorize_selected(
                source.native_worker_creator()?,
                page,
                target.clone(),
                url.to_string(),
                source.request_initiator_url()?,
                source.document_referrer_policy(),
            )
        } else {
            source_backend.authorize(
                source.native_worker_creator()?,
                target.clone(),
                url.to_string(),
                source.request_initiator_url()?,
                source.document_referrer_policy(),
            )
        }
        .map_err(|_| error("SecurityError"))?
        .ok_or_else(|| error("SecurityError"))?;
        Some(crate::navigation::ScriptNavigationAdmission { authority, target })
    } else {
        None
    };
    if !api_dispatched {
        let owner = state
            .global_object
            .to_local(scope)
            .and_then(|global| binding_state_for_receiver(scope, global))
            .ok_or_else(|| error("SecurityError"))?;
        let context = owner
            .global_object
            .to_local(scope)
            .and_then(|global| global.get_creation_context(scope))
            .ok_or_else(|| error("SecurityError"))?;
        let scope = &mut v8::ContextScope::new(scope, context);
        if !navigation_api::begin_location_navigation(scope, &owner, &url, replace, reload)? {
            return Ok(());
        }
        if !document.current(state) {
            return Ok(());
        }
    }
    state
        .pending_location_navigation
        .borrow_mut()
        .replace(LocationNavigation {
            execution_observer: None,
            navigation_operation: navigation_api::capture_current_native_operation(state),
            download: None,
            navigation_destination: if api_dispatched {
                None
            } else {
                state.pending_navigation_destination()
            },
            script_authority,
            form_authority: None,
            url: url.to_string(),
            replace,
            reload,
            post: None,
            referrer_policy: None,
        });
    *state.location_url.borrow_mut() = url;
    Ok(())
}
/// Trusted Types pre-navigation check of a `javascript:` URL set through
/// Location (CSP "Should navigation request of type be blocked by Content
/// Security Policy?", the `require-trusted-types-for` pre-navigation check).
/// The policy is the initiator's: the document whose script set the URL.
///
/// When that document requires Trusted Types for script, its default policy's
/// `createScript` receives the URL without the `javascript:` prefix and the
/// sink name `Location href`, and the string it returns replaces the script.
/// Without a default policy, when it returns null or undefined, or when it
/// throws (the exception is not rethrown), the policy owner is asked about
/// the sink: it reports one violation per policy and answers whether any of
/// them is enforced. Returns the URL to navigate to, or `None` when the
/// navigation is blocked (an enforced violation, or a replacement that is
/// not a valid URL).
fn javascript_url_pre_navigation(
    scope: &mut v8::PinScope,
    initiator: &V8BindingState,
    url: Url,
) -> Result<Option<Url>> {
    const SINK: &str = "Location href";
    let required_by_host =
        initiator.check_trusted_types_policy(&crate::trusted_types::PolicyCheck::SinkRequired)?;
    if required_by_host != Some(true)
        && !initiator
            .trusted_registry
            .borrow()
            .requires(TrustedKind::Script)
    {
        return Ok(Some(url));
    }
    let serialized = url.to_string();
    let Some(source) = serialized.strip_prefix("javascript:") else {
        return Ok(Some(url));
    };
    let callback = initiator
        .trusted_policies
        .borrow()
        .values()
        .find(|policy| policy.name == "default")
        .and_then(|policy| policy.create_script.clone());
    if let Some(callback) = callback {
        let converted = {
            v8::tc_scope!(let caught, scope);
            let callback = callback
                .to_local(caught)
                .ok_or(V8BindingError::Allocation("Trusted Types callback"))?;
            let undefined = v8::undefined(caught).into();
            let input = v8::String::new(caught, source)
                .ok_or(V8BindingError::Allocation("javascript: URL source"))?;
            let kind = v8::String::new(caught, TrustedKind::Script.interface_name())
                .ok_or(V8BindingError::Allocation("trusted type name"))?;
            let sink = v8::String::new(caught, SINK)
                .ok_or(V8BindingError::Allocation("trusted sink name"))?;
            let converted =
                match callback.call(caught, undefined, &[input.into(), kind.into(), sink.into()]) {
                    Some(value) if !value.is_null_or_undefined() => value.to_string(caught),
                    _ => None,
                };
            if caught.has_terminated() {
                caught.rethrow();
                return Err(V8BindingError::JavaScriptException);
            }
            if caught.has_caught() {
                caught.reset();
            }
            match converted {
                Some(value) => Some(rust_string_preserving_utf16(caught, value)?),
                None => None,
            }
        };
        if initiator.execution_retired() {
            return Ok(None);
        }
        if let Some(converted) = converted {
            return Ok(Url::parse(&format!("javascript:{converted}")).ok());
        }
    }
    if required_by_host == Some(true)
        && initiator.check_trusted_types_policy(&crate::trusted_types::PolicyCheck::Sink {
            sink: SINK.into(),
            input: source.to_owned(),
            location: trusted_source_location(scope),
        })? == Some(true)
    {
        return Ok(Some(url));
    }
    Ok(None)
}
pub(super) fn set(
    scope: &mut v8::PinScope,
    state: &V8BindingState,
    id: u64,
    member: &str,
    value: v8::Local<v8::Value>,
) -> Result<()> {
    brand(state, id)?;
    let value = value
        .to_string(scope)
        .ok_or(V8BindingError::JavaScriptException)?
        .to_rust_string_lossy(scope);
    // Web IDL conversion still happens, but a Location without a relevant
    // document performs no URL parsing, mutation or navigation.
    if state.execution_retired() {
        return Ok(());
    }
    if member != "href" {
        check(scope, state)?;
    }
    let mut url = committed_url(state);
    match member {
        "href" => url = resolve(scope, state, &value)?,
        "protocol" => {
            // A malformed scheme is a Location syntax error. A syntactically
            // valid scheme rejected by the URL scheme-override constraints
            // instead leaves this URL and its navigation queue untouched.
            let scheme = value.split(':').next().unwrap_or_default();
            let mut bytes = scheme.bytes();
            if !bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
            {
                return Err(error("SyntaxError"));
            }
            if url::quirks::set_protocol(&mut url, &value).is_err() {
                return Ok(());
            }
            if !matches!(url.scheme(), "http" | "https") {
                return Ok(());
            }
        }
        "host" => {
            let _ = url::quirks::set_host(&mut url, &value);
        }
        "hostname" => {
            let _ = url::quirks::set_hostname(&mut url, &value);
        }
        "port" => {
            let _ = url::quirks::set_port(&mut url, &value);
        }
        "pathname" => url::quirks::set_pathname(&mut url, &value),
        "search" => {
            let fragment = url.fragment().map(str::to_owned);
            url.set_fragment(None);
            url.set_query(None);
            if !value.is_empty() {
                let query = value
                    .strip_prefix('?')
                    .unwrap_or(&value)
                    .replace('#', "%23");
                let encoding = hyperlinks::document_encoding(state, state.document_root())?;
                url = hyperlinks::parse(&format!("{url}?{query}"), None, encoding)
                    .map_err(|_| error("SyntaxError"))?;
            }
            url.set_fragment(fragment.as_deref());
        }
        "hash" => {
            if !set_location_hash(&mut url, &value) {
                return Ok(());
            }
        }
        _ => return Err(error("TypeError")),
    }
    navigate(scope, state, url, false, false)
}
/// Location's hash setter. Unlike `URL.hash` and `a.hash`, it does not turn
/// the empty string into "no fragment": the result keeps an empty fragment,
/// so `location.hash = ''` on `...#x` is a fragment navigation to `...#`
/// and not a navigation that loads the document again. False when there is
/// nothing to navigate to (an absent fragment stays absent for '').
fn set_location_hash(url: &mut Url, value: &str) -> bool {
    let previous = url.fragment().map(str::to_owned);
    url::quirks::set_hash(url, value);
    if url.fragment().is_none() && previous.is_some() && url.scheme() != "javascript" {
        url.set_fragment(Some(""));
    }
    url.fragment() != previous.as_deref()
}
pub(super) fn operation<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &V8BindingState,
    id: u64,
    member: &str,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<Option<v8::Local<'s, v8::Value>>> {
    brand(state, id)?;
    if !matches!(member, "replace" | "assign") && !state.execution_retired() {
        check(scope, state)?;
    }
    match member {
        "toString" => return get(scope, state, id, "href").map(Some),
        "assign" | "replace" => {
            let value = args
                .get(0)
                .to_string(scope)
                .ok_or(V8BindingError::JavaScriptException)?
                .to_rust_string_lossy(scope);
            if state.execution_retired() {
                return Ok(None);
            }
            if member == "assign" {
                check(scope, state)?;
            }
            let url = resolve(scope, state, &value)?;
            navigate(scope, state, url, member == "replace", false)?;
        }
        "reload" => {
            let url = state.location_url.borrow().clone();
            navigate(scope, state, url, true, true)?;
        }
        _ => return Err(error("TypeError")),
    }
    Ok(None)
}

#[cfg(test)]
mod installation_tests {
    use super::*;
    #[test]
    fn valid_incompatible_scheme_override_keeps_location_and_navigation_unchanged() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state = install_generated_bindings(scope, context,
            Rc::new(RefCell::new(oryn_dom::html::parse("<body>").into_runtime().unwrap())),
            RealmId(323), 1).unwrap();
        for initial in ["https://example.test/path?q#hash", "data:text/html,body"] {
            state.commit_location(initial).unwrap();
            assert!(eval(scope, r#"(()=>{
                const before=location.href;
                const values=before.startsWith('data:')?['http','https','file','ftp']:['x','data','file','http+x'];
                for(const value of values){location.protocol=value;if(location.href!==before)throw Error('URL changed');}
                let converted=0;const sentinel={};
                try{location.protocol={toString(){converted++;throw sentinel}};throw Error('missing conversion throw')}
                catch(error){if(error!==sentinel)throw error;}
                if(converted!==1||location.href!==before)throw Error('conversion changed URL');
                try{location.protocol=':';throw Error('missing SyntaxError')}catch(error){if(error.name!=='SyntaxError')throw error;}
                return true;
            })()"#).is_true());
            assert!(state.take_location_navigation().is_none());
            assert_eq!(state.location_url.borrow().as_str(), initial);
        }
    }
    #[test]
    fn requested_cross_document_navigation_is_not_observable_before_commit() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state = install_generated_bindings(
            scope,
            context,
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body>").into_runtime().unwrap(),
            )),
            RealmId(324),
            1,
        )
        .unwrap();
        const COMMITTED: &str = "https://example.test/path?q#hash";
        state.commit_location(COMMITTED).unwrap();
        // Every getter keeps reporting the Document's URL while another
        // document is only requested, whoever requested it.
        assert!(
            eval(
                scope,
                r#"(()=>{
                const before=[location.href,location.origin,location.protocol,location.host,
                    location.hostname,location.port,location.pathname,location.search,
                    location.hash,String(location),document.URL].join(' ');
                location.href='https://other.test:8443/requested?secret=1#x';
                const after=[location.href,location.origin,location.protocol,location.host,
                    location.hostname,location.port,location.pathname,location.search,
                    location.hash,String(location),document.URL].join(' ');
                return before===after&&location.href==='https://example.test/path?q#hash';
            })()"#
            )
            .is_true()
        );
        assert_eq!(
            state.take_location_navigation().unwrap().url,
            "https://other.test:8443/requested?secret=1#x"
        );
        // A component setter starts from the Document's URL, not from the
        // earlier request.
        assert!(eval(scope, "location.pathname='/next';location.href").is_string());
        assert_eq!(
            state.take_location_navigation().unwrap().url,
            "https://example.test/next?q#hash"
        );
        // The loader's commit is what Location reports next.
        state
            .commit_location("https://example.test/next?q#hash")
            .unwrap();
        assert!(
            eval(
                scope,
                "location.href==='https://example.test/next?q#hash'&&location.pathname==='/next'"
            )
            .is_true()
        );
    }
    #[test]
    fn javascript_url_pre_navigation_runs_default_policy_and_asks_policy_owner() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let state = install_generated_bindings(
            scope,
            context,
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body>").into_runtime().unwrap(),
            )),
            RealmId(324),
            1,
        )
        .unwrap();
        let url = || Url::parse("javascript:run()").unwrap();
        let check = |scope: &mut v8::PinScope| {
            javascript_url_pre_navigation(scope, &state, url())
                .unwrap()
                .map(String::from)
        };
        // No Trusted Types requirement: the URL is unchanged.
        assert_eq!(check(scope).as_deref(), Some("javascript:run()"));
        let sinks = Rc::new(RefCell::new(Vec::new()));
        let saved = sinks.clone();
        let enforcing = Rc::new(std::cell::Cell::new(false));
        let enforcing_hook = enforcing.clone();
        state.set_trusted_types_policy(Rc::new(move |_, check| {
            Ok(match check {
                crate::trusted_types::PolicyCheck::Sink { sink, input, .. } => {
                    saved.borrow_mut().push((sink.clone(), input.clone()));
                    !enforcing_hook.get()
                }
                _ => true,
            })
        }));
        let reported = || std::mem::take(&mut *sinks.borrow_mut());
        let violation = vec![("Location href".to_owned(), "run()".to_owned())];
        // No default policy: report-only continues, enforcement blocks.
        assert_eq!(check(scope).as_deref(), Some("javascript:run()"));
        assert_eq!(reported(), violation);
        enforcing.set(true);
        assert_eq!(check(scope), None);
        assert_eq!(reported(), violation);
        // The default policy replaces the script and no violation is reported.
        let install = r#"globalThis.mode='replace';globalThis.calls=[];
            trustedTypes.createPolicy('default',{createScript(input,type,sink){
                calls.push(input+'|'+type+'|'+sink);
                if(mode==='throw')throw new Error('refused');
                if(mode==='null')return null;
                if(mode==='invalid')return '//make:invalid/';
                return input.replace('run','changed');
            }});true"#;
        assert!(eval(scope, install).is_true());
        assert_eq!(check(scope).as_deref(), Some("javascript:changed()"));
        assert!(reported().is_empty());
        let called = "calls.length===1&&calls[0]==='run()|TrustedScript|Location href'";
        assert!(eval(scope, called).is_true());
        // A replacement that is not a URL blocks without a violation.
        assert!(eval(scope, "mode='invalid';true").is_true());
        assert_eq!(check(scope), None);
        assert!(reported().is_empty());
        // Null and a thrown exception are violations; nothing is rethrown.
        for mode in ["null", "throw"] {
            assert!(eval(scope, &format!("mode='{mode}';true")).is_true());
            enforcing.set(true);
            assert_eq!(check(scope), None, "{mode}");
            assert_eq!(reported(), violation, "{mode}");
            enforcing.set(false);
            assert_eq!(check(scope).as_deref(), Some("javascript:run()"), "{mode}");
            assert_eq!(reported(), violation, "{mode}");
            assert!(eval(scope, "calls.length>0").is_true());
        }
    }
    #[test]
    fn location_hash_setter_keeps_an_empty_fragment() {
        let hash = |initial: &str, value: &str| {
            let mut url = Url::parse(initial).unwrap();
            let changed = set_location_hash(&mut url, value);
            (changed, url.to_string())
        };
        // Clearing a fragment stays a fragment navigation.
        assert_eq!(
            hash("https://example.test/p?q#old", ""),
            (true, "https://example.test/p?q#".into())
        );
        assert_eq!(
            hash("https://example.test/p#old", "#"),
            (true, "https://example.test/p#".into())
        );
        assert_eq!(
            hash("https://example.test/p#old", "#new"),
            (true, "https://example.test/p#new".into())
        );
        assert_eq!(
            hash("https://example.test/p", "new"),
            (true, "https://example.test/p#new".into())
        );
        // Nothing to do: same fragment, or none before and none asked for.
        assert_eq!(
            hash("https://example.test/p#old", "old"),
            (false, "https://example.test/p#old".into())
        );
        assert_eq!(
            hash("https://example.test/p", ""),
            (false, "https://example.test/p".into())
        );
        assert_eq!(
            hash("https://example.test/p#", ""),
            (false, "https://example.test/p#".into())
        );
    }
    fn eval<'s>(scope: &mut v8::PinScope<'s, '_>, source: &str) -> v8::Local<'s, v8::Value> {
        let source = v8::String::new(scope, source).unwrap();
        v8::Script::compile(scope, source, None)
            .unwrap()
            .run(scope)
            .unwrap()
    }
    #[test]
    fn same_window_reinstallation_preserves_unforgeable_accessors_and_updates_location() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let first = install_generated_bindings(
            scope,
            context,
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body><p>old</p>")
                    .into_runtime()
                    .unwrap(),
            )),
            RealmId(321),
            1,
        )
        .unwrap();
        first.commit_location("https://example.test/old").unwrap();
        assert!(eval(scope,"globalThis.oldLocation=location;globalThis.oldDocument=document;globalThis.oldDescriptor=Object.getOwnPropertyDescriptor(globalThis,'location');oldDescriptor.configurable===false&&oldDescriptor.enumerable===true&&oldDescriptor.get.name==='get location'&&oldDescriptor.get.length===0&&oldDescriptor.set.name==='set location'&&oldDescriptor.set.length===1").is_true());
        first.retire_execution();
        first.refresh_connected_wrapper_roots(scope);
        let second = install_generated_bindings(
            scope,
            context,
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body><p>new</p>")
                    .into_runtime()
                    .unwrap(),
            )),
            RealmId(321),
            2,
        )
        .unwrap();
        second.commit_location("https://example.test/new").unwrap();
        assert!(eval(scope,"(()=>{const current=Object.getOwnPropertyDescriptor(globalThis,'location');return current.get===oldDescriptor.get&&current.set===oldDescriptor.set&&!current.configurable&&current.enumerable&&oldDescriptor.get.call(globalThis)===location&&location.href==='https://example.test/new'&&oldLocation!==location&&oldLocation.href==='about:blank'&&oldDocument.body.textContent==='old'&&document.body.textContent==='new'&&!Reflect.deleteProperty(globalThis,'location')&&!Reflect.defineProperty(globalThis,'location',{value:1})})()").is_true());
    }
    #[test]
    fn authored_nonconfigurable_location_is_not_adopted_as_native_accessor() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope,&mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        eval(
            scope,
            "Object.defineProperty(globalThis,'location',{value:17,configurable:false})",
        );
        let result = install_generated_bindings(
            scope,
            context,
            Rc::new(RefCell::new(
                oryn_dom::html::parse("<body>").into_runtime().unwrap(),
            )),
            RealmId(322),
            1,
        );
        assert!(matches!(
            result,
            Err(V8BindingError::Allocation("Window.location property"))
        ));
        assert_eq!(eval(scope, "location").int32_value(scope), Some(17));
    }
}
