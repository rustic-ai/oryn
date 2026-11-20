//! Window scroll APIs share the document's native scrolling state.
use super::*;

struct Installed;

pub(super) fn install(
    scope: &mut v8::PinScope,
    context: v8::Local<v8::Context>,
) -> Result<(), V8BindingError> {
    if context.get_slot::<Installed>().is_some() {
        return Ok(());
    }
    for name in ["scrollX", "scrollY", "pageXOffset", "pageYOffset"] {
        let key = v8::String::new(scope, name)
            .ok_or(V8BindingError::Allocation("Window scroll property"))?;
        let getter = v8::Function::builder(get)
            .data(key.into())
            .length(0)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .ok_or(V8BindingError::Allocation("Window scroll getter"))?;
        getter.set_name(
            v8::String::new(scope, &format!("get {name}"))
                .ok_or(V8BindingError::Allocation("Window scroll getter name"))?,
        );
        let setter = v8::Function::builder(replace)
            .data(key.into())
            .length(1)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .ok_or(V8BindingError::Allocation("Window scroll setter"))?;
        setter.set_name(
            v8::String::new(scope, &format!("set {name}"))
                .ok_or(V8BindingError::Allocation("Window scroll setter name"))?,
        );
        let mut descriptor = v8::PropertyDescriptor::new_from_get_set(getter.into(), setter.into());
        descriptor.set_enumerable(true);
        descriptor.set_configurable(true);
        if context
            .global(scope)
            .define_property(scope, key.into(), &descriptor)
            != Some(true)
        {
            return Err(V8BindingError::Allocation("Window scroll accessor"));
        }
    }
    for name in ["scroll", "scrollTo", "scrollBy"] {
        let key = v8::String::new(scope, name)
            .ok_or(V8BindingError::Allocation("Window scroll operation name"))?;
        let function = v8::Function::builder(scroll)
            .data(key.into())
            .length(0)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .ok_or(V8BindingError::Allocation("Window scroll operation"))?;
        function.set_name(key);
        if context.global(scope).define_own_property(
            scope,
            key.into(),
            function.into(),
            v8::PropertyAttribute::NONE,
        ) != Some(true)
        {
            return Err(V8BindingError::Allocation("Window scroll method"));
        }
    }
    // CSSOM View lets a user agent ignore requests to move or resize its
    // window, and this engine always does. The operations exist so that
    // callers do not fail on a missing function.
    for name in ["moveTo", "moveBy", "resizeTo", "resizeBy"] {
        let key = v8::String::new(scope, name)
            .ok_or(V8BindingError::Allocation("Window geometry operation name"))?;
        let function = v8::Function::builder(ignore_geometry_request)
            .length(2)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .ok_or(V8BindingError::Allocation("Window geometry operation"))?;
        function.set_name(key);
        if context.global(scope).define_own_property(
            scope,
            key.into(),
            function.into(),
            v8::PropertyAttribute::NONE,
        ) != Some(true)
        {
            return Err(V8BindingError::Allocation("Window geometry method"));
        }
    }
    context.set_slot(Rc::new(Installed));
    Ok(())
}

/// `moveTo(long, long)` and its three siblings: receiver check, arity and
/// argument conversion as Web IDL requires, then nothing.
fn ignore_geometry_request(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    if receiver(scope, args.this()).is_none() {
        return;
    }
    if args.length() < 2 {
        throw_type_error(
            scope,
            "Window move and resize operations require 2 arguments",
        );
        return;
    }
    for index in 0..2 {
        // A failed conversion leaves its own exception pending.
        if args.get(index).int32_value(scope).is_none() {
            return;
        }
    }
}

fn receiver(scope: &mut v8::PinScope, object: v8::Local<v8::Object>) -> Option<Rc<V8BindingState>> {
    let state = binding_state_for_receiver(scope, object);
    let Some(state) = state.filter(|state| {
        state.binding_global == BindingGlobal::Window
            && global_events::is_global(scope, state, object)
    }) else {
        throw_type_error(scope, "Window scrolling requires a Window receiver");
        return None;
    };
    global_events::check_window_access(scope, &state, object).then_some(state)
}

fn root(state: &V8BindingState) -> Option<NodeId> {
    if state.execution_retired() {
        return None;
    }
    state
        .dom
        .borrow()
        .first_element_child(state.document_root())
        .ok()
        .flatten()
}

fn get(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    let Some(state) = receiver(scope, args.this()) else {
        return;
    };
    let offset = root(&state)
        .and_then(|root| state.scroll_offsets.borrow().get(&root).copied())
        .unwrap_or_default();
    let horizontal = matches!(
        args.data().to_rust_string_lossy(scope).as_str(),
        "scrollX" | "pageXOffset"
    );
    rv.set(v8::Number::new(scope, if horizontal { offset.0 } else { offset.1 }).into());
}

fn replace(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _rv: v8::ReturnValue) {
    let Some(_state) = receiver(scope, args.this()) else {
        return;
    };
    let Ok(key) = v8::Local::<v8::Name>::try_from(args.data()) else {
        return;
    };
    if args
        .this()
        .define_own_property(scope, key, args.get(0), v8::PropertyAttribute::NONE)
        != Some(true)
    {
        throw_type_error(scope, "Cannot replace Window scroll property");
    }
}

fn scroll(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _rv: v8::ReturnValue) {
    let Some(state) = receiver(scope, args.this()) else {
        return;
    };
    let result = (|| {
        let requested = scroll_coordinates(scope, &args)?;
        // Resolve the active document after conversion: getters can navigate or
        // replace its document element.
        if let Some(root) = root(&state) {
            let relative = args.data().to_rust_string_lossy(scope) == "scrollBy";
            perform_scroll_in_scope(scope, &state, root, requested, relative)?;
        }
        Ok::<_, V8BindingError>(())
    })();
    if let Err(error) = result {
        throw_binding_error(scope, &error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_and_resize_operations_are_window_no_ops() {
        super::super::tests::initialize_v8();
        let mut isolate = v8::Isolate::new(Default::default());
        v8::scope!(let scope, &mut isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let dom = Rc::new(RefCell::new(
            oryn_dom::html::parse("<body></body>")
                .into_runtime()
                .unwrap(),
        ));
        let _state = install_generated_bindings(scope, context, dom, RealmId(0), 1).unwrap();
        let failures = super::super::test_eval::eval(
            scope,
            r#"(()=>{
                const failed=[];
                const throwsType=fn=>{try{fn();return false}catch(e){return e instanceof TypeError}};
                const sentinel={};
                for(const name of ['moveTo','moveBy','resizeTo','resizeBy']){
                    const f=globalThis[name],d=Object.getOwnPropertyDescriptor(globalThis,name);
                    if(typeof f!=='function'||f.name!==name||f.length!==2){failed.push(name+' shape');continue}
                    if(!d.writable||!d.enumerable||!d.configurable)failed.push(name+' descriptor');
                    if(!throwsType(()=>f.call({},1,2)))failed.push(name+' receiver');
                    if(!throwsType(()=>f.call(globalThis,1)))failed.push(name+' arity');
                    if(!throwsType(()=>Reflect.construct(f,[1,2])))failed.push(name+' construct');
                    if(f.call(globalThis,10,'20')!==undefined)failed.push(name+' result');
                    let thrown;
                    try{f.call(globalThis,{valueOf(){throw sentinel}},0)}catch(e){thrown=e}
                    if(thrown!==sentinel)failed.push(name+' conversion exception');
                }
                return failed.join(',');
            })()"#,
        );
        assert_eq!(failures.to_rust_string_lossy(scope), "");
    }
}
