//! Element event handler content attributes: HTML "internal raw uncompiled
//! handler" bookkeeping and "getting the current value of the event handler".
//!
//! A content attribute only records that its handler is uncompiled. The body
//! is compiled the first time the handler is read by the IDL getter or by
//! event dispatch, with the element's node document, its form owner and the
//! element itself as nested object scopes. A compilation failure is reported
//! once and leaves the handler null. Window-reflecting body/frameset handlers
//! and animation/transition handlers keep their own registrations, and an
//! `on*` attribute with no IDL accessor keeps the eager own-property path.
use super::*;

const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";

/// Listed form-associated elements whose form owner joins the scope chain.
/// Form-associated custom elements are not resolved here.
const FORM_ASSOCIATED: &[&str] = &[
    "button", "fieldset", "input", "object", "output", "select", "textarea", "img",
];

/// A newly wrapped element activates content attributes that have no compiled
/// or author-assigned handler yet. Nothing is compiled here.
pub(super) fn register(
    state: &V8BindingState,
    node: NodeId,
    name: &str,
) -> Result<(), V8BindingError> {
    let key = (node, name.to_owned());
    if state.event_handlers.borrow().contains_key(&key) {
        return Ok(());
    }
    state.uncompiled_event_handlers.borrow_mut().insert(key);
    state
        .dom
        .borrow_mut()
        .set_event_listener_presence(node, &name[2..], true)?;
    Ok(())
}

/// Attribute change steps for a null-namespace `on*` attribute: a present
/// attribute replaces the handler with its uncompiled body; removal clears it.
pub(super) fn attribute_changed(
    state: &V8BindingState,
    node: NodeId,
    name: &str,
) -> Result<(), V8BindingError> {
    let present = state
        .dom
        .borrow()
        .attribute_in_null_namespace(node, name)
        .ok()
        .flatten()
        .is_some();
    let key = (node, name.to_owned());
    let previous = state.event_handlers.borrow_mut().remove(&key);
    drop(previous);
    if present {
        state.uncompiled_event_handlers.borrow_mut().insert(key);
    } else {
        state.uncompiled_event_handlers.borrow_mut().remove(&key);
    }
    state
        .dom
        .borrow_mut()
        .set_event_listener_presence(node, &name[2..], present)?;
    Ok(())
}

/// Compile a pending content handler before its value is read. Compilation
/// cannot run author code; the error report afterwards can.
pub(super) fn compile_pending(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    node: NodeId,
    member: &str,
) -> Result<(), V8BindingError> {
    let key = (node, member.to_owned());
    if !state.uncompiled_event_handlers.borrow_mut().remove(&key) {
        return Ok(());
    }
    let (source, document, form) = {
        let dom = state.dom.borrow();
        let Some(source) = dom
            .attribute_in_null_namespace(node, member)
            .ok()
            .flatten()
            .map(str::to_owned)
        else {
            return Ok(());
        };
        let form = if FORM_ASSOCIATED
            .iter()
            .any(|name| dom.is_element(node, HTML_NAMESPACE, name))
        {
            dom.form_owner(node).ok().flatten()
        } else {
            None
        };
        (source, dom.node_document(node).ok().flatten(), form)
    };
    let Some(context) = state.realm_context.to_local(scope) else {
        return Ok(());
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    // Outermost first: V8 nests each extension inside the previous one, so
    // the element is consulted before its form owner and its document.
    let mut extensions = Vec::with_capacity(3);
    if let Some(document) = document {
        extensions.push(wrap_node(scope, state, document)?);
    }
    if let Some(form) = form {
        extensions.push(wrap_node(scope, state, form)?);
    }
    extensions.push(wrap_node(scope, state, node)?);
    let (function, exception, message) = {
        v8::tc_scope!(let tc, scope);
        let function = compile(tc, &source, &extensions);
        let exception = tc.exception();
        let message = tc.message();
        if !tc.is_execution_terminating() {
            tc.reset();
        }
        (function, exception, message)
    };
    match function {
        Some(function) => {
            let value: v8::Local<v8::Value> = function.into();
            state
                .event_handlers
                .borrow_mut()
                .insert(key, v8::Global::new(scope, value));
        }
        None => {
            state
                .dom
                .borrow_mut()
                .set_event_listener_presence(node, &member[2..], false)?;
            if let Some(exception) = exception
                && !scope.is_execution_terminating()
            {
                let _ = global_events::report_exception(scope, exception, message);
            }
        }
    }
    Ok(())
}

/// Compile author text strictly as the body of `function(event)`.
fn compile<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: &str,
    extensions: &[v8::Local<v8::Object>],
) -> Option<v8::Local<'s, v8::Function>> {
    let source = v8::String::new(scope, source)?;
    let event = v8::String::new(scope, "event")?;
    let mut source = v8::script_compiler::Source::new(source, None);
    v8::script_compiler::compile_function(
        scope,
        &mut source,
        &[event],
        extensions,
        v8::script_compiler::CompileOptions::NoCompileOptions,
        v8::script_compiler::NoCacheReason::NoReason,
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::check_global_event_prototype_script;

    #[test]
    fn content_handlers_compile_lazily_with_element_form_and_document_scopes() {
        check_global_event_prototype_script(
            r#"(()=>{
          const check=(value,label)=>{if(!value)throw Error(label)};
          const errors=[];onerror=(message,file,line,column,error)=>{errors.push(error);return true};
          const click=target=>target.dispatchEvent(new Event('click',{bubbles:true,cancelable:true}));
          document.body.innerHTML='<table><tr id=row><td id=cell onclick="globalThis.seen=[typeof cellIndex,typeof cells,typeof createElement,typeof own,typeof rowOwn,typeof innerOwn,typeof event,this.id]"><img id=inner></td></tr></table>'
            +'<form id=owner><button id=control type=button onclick="globalThis.formSeen=[typeof autofocus,typeof encoding,typeof formOwn,typeof cite,typeof createElement]"><q id=quote></q></button>'
            +'<div id=unowned onclick="globalThis.unownedSeen=typeof encoding"></div></form>'
            +'<p id=inert onclick="} parsed {"></p>';
          const id=name=>document.getElementById(name);
          id('cell').own={};id('row').rowOwn={};id('inner').innerOwn={};id('owner').formOwn={};
          click(id('inner'));
          check(JSON.stringify(seen)==='["number","undefined","function","object","undefined","undefined","object","cell"]','element scopes: '+JSON.stringify(seen));
          click(id('quote'));
          check(JSON.stringify(formSeen)==='["boolean","string","object","undefined","function"]','form owner scopes: '+JSON.stringify(formSeen));
          click(id('unowned'));
          check(unownedSeen==='undefined','ancestor form entered the scope of an unlisted element');
          const inert=id('inert');
          check(errors.length===0,'wrapping compiled a handler');
          click(inert);
          check(errors.length===1&&errors[0] instanceof SyntaxError,'parsed syntax error report');
          check(inert.onclick===null&&errors.length===1,'syntax error reported repeatedly');
          const plain=document.createElement('div');
          plain.setAttribute('onclick','} invalid {');
          check(errors.length===1,'attribute setter compiled handler');
          click(plain);
          check(errors.length===2&&plain.onclick===null,'lazy syntax report');
          click(plain);
          check(errors.length===2,'failed handler recompiled');
          globalThis.ran=0;
          plain.setAttribute('onclick','ran++;return false');
          const compiled=plain.onclick;
          check(typeof compiled==='function'&&compiled===plain.onclick,'getter compiles once');
          check(!click(plain)&&ran===1,'compiled handler dispatch and cancellation');
          plain.onclick();
          check(ran===2,'reflected handler call');
          plain.setAttribute('onclick','ran+=10');
          check(plain.onclick!==compiled,'attribute change kept the old function');
          click(plain);
          check(ran===12,'replacement handler');
          plain.setAttribute('onclick','} discarded {');
          plain.onclick=()=>{ran+=100};
          click(plain);
          check(ran===112&&errors.length===2,'assignment did not discard pending source');
          plain.setAttribute('onclick','ran+=1000');
          plain.removeAttribute('onclick');
          check(plain.onclick===null,'removal did not clear handler');
          click(plain);
          check(ran===112,'removed handler ran');
          return true;
        })()"#,
        );
    }
}
