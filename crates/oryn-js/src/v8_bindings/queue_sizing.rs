//! Queuing strategy size algorithms and queue-with-sizes totals.
//!
//! A stream constructed by a page with a strategy `size` function carries a
//! `Sizing`: the function, and the size recorded for each queued chunk. Its
//! queue total is the sum of those sizes. Every other stream, including the
//! streams the engine creates itself, has no `Sizing` and counts chunks.
use super::*;

/// The sizes of the chunks in a queue, oldest first, and their running total
/// ([[queueTotalSize]]).
///
/// Chunks leave a stream queue at several native sites which know nothing
/// about sizes. They always leave from the front, so the sizes of departed
/// chunks are the leading entries in excess of the queue length; they are
/// subtracted in order, as DequeueValue does, when the total is next needed.
#[derive(Default)]
struct Totals {
    sizes: VecDeque<f64>,
    total: f64,
}

impl Totals {
    /// The queue total for a queue which now holds `queued` chunks.
    fn total(&self, queued: usize) -> f64 {
        let mut total = self.total;
        let departed = self.sizes.len().saturating_sub(queued);
        for size in self.sizes.iter().take(departed) {
            total -= size;
            // Rounding may leave the total below zero.
            if total < 0.0 {
                total = 0.0;
            }
        }
        // A chunk queued without a recorded size counts as one.
        total + queued.saturating_sub(self.sizes.len()) as f64
    }

    /// Records the size of a chunk appended to a queue of `queued` chunks.
    fn push(&mut self, queued: usize, size: f64) {
        self.total = self.total(queued);
        let departed = self.sizes.len().saturating_sub(queued);
        self.sizes.drain(..departed);
        while self.sizes.len() < queued {
            self.sizes.push_back(1.0);
        }
        self.sizes.push_back(size);
        self.total += size;
    }
}

pub(super) struct Sizing {
    algorithm: stream_graph::Owned<v8::Function>,
    totals: Totals,
}

impl Sizing {
    pub(super) fn algorithm(&self) -> &stream_graph::Owned<v8::Function> {
        &self.algorithm
    }

    pub(super) fn push(&mut self, queued: usize, size: f64) {
        self.totals.push(queued, size);
    }
}

/// [[queueTotalSize]] of a default readable stream.
pub(super) fn readable_total(stream: &ReadableStreamRecord) -> f64 {
    match &stream.sizing {
        Some(sizing) => sizing.totals.total(stream.queue.len()),
        None => stream.queue.len() as f64,
    }
}

/// [[queueTotalSize]] of a writable stream. The close request has no size.
pub(super) fn writable_total(stream: &WritableStreamRecord) -> f64 {
    let queued = stream.queue.iter().filter(|r| r.chunk.is_some()).count();
    match &stream.sizing {
        Some(sizing) => sizing.totals.total(queued),
        None => queued as f64,
    }
}

fn range_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    message: &str,
) -> Result<v8::Local<'s, v8::Value>, V8BindingError> {
    let message =
        v8::String::new(scope, message).ok_or(V8BindingError::Allocation("queue error"))?;
    Ok(v8::Exception::range_error(scope, message))
}

/// Converts a QueuingStrategy dictionary: `highWaterMark` then `size` are
/// read, a `size` which is present must be callable (TypeError), and then
/// ExtractHighWaterMark refuses NaN and negative values (RangeError).
/// +Infinity is a valid high water mark.
pub(super) fn strategy<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    strategy: v8::Local<'s, v8::Value>,
    default: f64,
) -> Result<(f64, Option<Box<Sizing>>), V8BindingError> {
    let strategy = if strategy.is_null_or_undefined() {
        None
    } else {
        Some(v8::Local::<v8::Object>::try_from(strategy).map_err(|_| {
            V8BindingError::EventCallback("Queuing strategy must be an object".into())
        })?)
    };
    let high_water_mark = event_init_member(scope, strategy, "highWaterMark")
        .ok_or(V8BindingError::JavaScriptException)?;
    let high_water_mark = if high_water_mark.is_undefined() {
        None
    } else {
        Some(
            high_water_mark
                .number_value(scope)
                .ok_or(V8BindingError::JavaScriptException)?,
        )
    };
    let size =
        event_init_member(scope, strategy, "size").ok_or(V8BindingError::JavaScriptException)?;
    let sizing = if size.is_undefined() {
        None
    } else {
        let Ok(function) = v8::Local::<v8::Function>::try_from(size) else {
            let error =
                readable_streams::type_error(scope, "Queuing strategy size must be a function")?;
            scope.throw_exception(error);
            return Err(V8BindingError::JavaScriptException);
        };
        Some(Box::new(Sizing {
            algorithm: stream_graph::Owned::new(scope, function),
            totals: Totals::default(),
        }))
    };
    let high_water_mark = match high_water_mark {
        None => default,
        Some(value) if value.is_nan() || value < 0.0 => {
            let error = range_error(scope, "Invalid highWaterMark")?;
            scope.throw_exception(error);
            return Err(V8BindingError::JavaScriptException);
        }
        Some(value) => value,
    };
    Ok((high_water_mark, sizing))
}

/// Gives the two sides of a new TransformStream their size algorithms.
pub(super) fn install(
    state: &V8BindingState,
    readable: u64,
    readable_sizing: Option<Box<Sizing>>,
    writable: u64,
    writable_sizing: Option<Box<Sizing>>,
) -> Result<(), V8BindingError> {
    match &mut *platform_object_mut(state, readable)? {
        PlatformObjectRecord::ReadableStream(stream) => stream.sizing = readable_sizing,
        _ => return Err(V8BindingError::Allocation("ReadableStream record")),
    }
    match &mut *platform_object_mut(state, writable)? {
        PlatformObjectRecord::WritableStream(stream) => stream.sizing = writable_sizing,
        _ => return Err(V8BindingError::Allocation("WritableStream record")),
    }
    Ok(())
}

/// What ReadableStreamDefaultControllerEnqueue does with a chunk after the
/// strategy's size algorithm has run.
pub(super) enum SizedEnqueue {
    /// No author size algorithm applies to this enqueue.
    Unsized,
    /// size() returned this valid size; the chunk is appended to the queue
    /// whatever size() did to the stream's read requests or close request in
    /// the meantime.
    Queue(f64),
    /// size() closed or errored the stream; the chunk can never be read.
    Discard,
}

/// Runs the readable strategy's size() for a chunk which is about to be
/// queued. It is not run for a chunk which a pending read request (or the
/// engine's own body consumer or tee, which stand for one) takes directly.
/// size() is author code and may re-enter the stream: enqueue, close, error,
/// read, cancel, pipe. No record borrow is held across the call and the
/// stream state is read again afterwards.
///
/// size() throwing, or returning a size EnqueueValueWithSize refuses (NaN,
/// negative, +Infinity: RangeError), errors the stream and the exception
/// reaches the caller of enqueue(). For a TransformStream the writable side
/// is errored too and the caller sees the readable side's stored error.
pub(super) fn readable_chunk_size(
    scope: &mut v8::PinScope,
    state: &Rc<V8BindingState>,
    readable: u64,
    chunk: &stream_graph::Owned<v8::Value>,
) -> Result<SizedEnqueue, V8BindingError> {
    let (algorithm, writable) = match &*platform_object(state, readable)? {
        PlatformObjectRecord::ReadableStream(stream)
            if !stream.closed
                && stream.error.is_none()
                && stream.waiting.is_empty()
                && stream.consumer.is_none()
                && stream.bytes.is_none() =>
        {
            match &stream.sizing {
                Some(sizing) => (sizing.algorithm.clone(), stream.transform_writable_id),
                None => return Ok(SizedEnqueue::Unsized),
            }
        }
        _ => return Ok(SizedEnqueue::Unsized),
    };
    if chunk.is_serialized() || stream_tee::demand(state, readable)? == Some(true) {
        return Ok(SizedEnqueue::Unsized);
    }
    let algorithm = stream_graph::local(scope, algorithm);
    let value = stream_graph::local(scope, chunk);
    let receiver = v8::undefined(scope).into();
    let size = {
        v8::tc_scope!(let scope, scope);
        let number = algorithm
            .call(scope, receiver, &[value])
            .and_then(|result| result.number_value(scope));
        let reason = match number {
            Some(number) if number >= 0.0 && number.is_finite() => None,
            Some(_) => Some(range_error(
                scope,
                "Queuing strategy size must be a finite, non-negative number",
            )?),
            None => {
                if scope.has_terminated() || !scope.has_caught() {
                    scope.rethrow();
                    return Err(V8BindingError::JavaScriptException);
                }
                let exception = scope.exception();
                scope.reset();
                exception
            }
        };
        if let Some(reason) = reason {
            readable_streams::error(scope, state, readable, reason)?;
            let thrown = match writable {
                Some(writable) => {
                    writable_streams::error(scope, state, writable, reason)?;
                    match readable_streams::stored_error(scope, state, readable)? {
                        Some(stored) => stored,
                        None => v8::undefined(scope).into(),
                    }
                }
                None => reason,
            };
            scope.throw_exception(thrown);
            scope.rethrow();
            return Err(V8BindingError::JavaScriptException);
        }
        number.unwrap_or(0.0)
    };
    let record = platform_object(state, readable)?;
    let PlatformObjectRecord::ReadableStream(stream) = &*record else {
        return Err(V8BindingError::Allocation("ReadableStream record"));
    };
    if stream.error.is_some() || (stream.closed && stream.queue.is_empty()) {
        Ok(SizedEnqueue::Discard)
    } else {
        Ok(SizedEnqueue::Queue(size))
    }
}

/// The result of WritableStreamDefaultControllerGetChunkSize for one write.
pub(super) enum ChunkSize {
    /// No author size algorithm applies: the chunk counts as one.
    Count,
    /// size() returned this valid size.
    Size(f64),
    /// size() returned a size EnqueueValueWithSize refuses; the RangeError
    /// errors the stream once the write request has been queued.
    Invalid(stream_graph::Owned<v8::Value>),
}

/// Runs the writable strategy's size() for a chunk passed to write(). The
/// algorithm is gone once the stream is erroring, errored, closed, or its
/// close is in flight. size() throwing errors the stream at once; the write
/// is then rejected with the stored error by the caller's state check.
pub(super) fn writable_chunk_size<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state: &Rc<V8BindingState>,
    writable: u64,
    chunk: v8::Local<'s, v8::Value>,
) -> Result<ChunkSize, V8BindingError> {
    let algorithm = match &*platform_object(state, writable)? {
        PlatformObjectRecord::WritableStream(stream)
            if stream.error.is_none()
                && !stream.closed
                && !(stream.closing
                    && stream.busy
                    && stream.queue.front().is_some_and(|r| r.chunk.is_none())) =>
        {
            match &stream.sizing {
                Some(sizing) => sizing.algorithm.clone(),
                None => return Ok(ChunkSize::Count),
            }
        }
        _ => return Ok(ChunkSize::Count),
    };
    let algorithm = stream_graph::local(scope, algorithm);
    let receiver = v8::undefined(scope).into();
    v8::tc_scope!(let scope, scope);
    let number = algorithm
        .call(scope, receiver, &[chunk])
        .and_then(|result| result.number_value(scope));
    match number {
        Some(number) if number >= 0.0 && number.is_finite() => Ok(ChunkSize::Size(number)),
        Some(_) => {
            let reason = range_error(
                scope,
                "Queuing strategy size must be a finite, non-negative number",
            )?;
            Ok(ChunkSize::Invalid(stream_graph::Owned::new(scope, reason)))
        }
        None => {
            if scope.has_terminated() || !scope.has_caught() {
                scope.rethrow();
                return Err(V8BindingError::JavaScriptException);
            }
            let reason = scope
                .exception()
                .ok_or(V8BindingError::JavaScriptException)?;
            scope.reset();
            writable_streams::error(scope, state, writable, reason)?;
            Ok(ChunkSize::Count)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::writable_streams::tests::run;
    use super::Totals;

    #[test]
    fn totals_follow_enqueue_and_dequeue_arithmetic() {
        let mut totals = Totals::default();
        assert_eq!(totals.total(0), 0.0);
        totals.push(0, 3.0);
        totals.push(1, 0.5);
        assert_eq!(totals.total(2), 3.5);
        // The oldest chunk left the queue at a site which records nothing.
        assert_eq!(totals.total(1), 0.5);
        totals.push(1, 2.0);
        assert_eq!(totals.sizes.len(), 2);
        assert_eq!(totals.total(2), 2.5);
        assert_eq!(totals.total(0), 0.0);
        // A chunk queued without a size counts as one.
        totals.push(3, 4.0);
        assert_eq!(totals.sizes.len(), 4);
        assert_eq!(totals.total(4), 7.5);
    }

    #[test]
    fn totals_clamp_rounding_below_zero() {
        let mut totals = Totals::default();
        totals.push(0, 1e-16);
        totals.push(1, 1.0);
        assert_eq!(totals.total(2), 1.0);
        assert_eq!(totals.total(1), 1.0 - 1e-16);
        assert!(totals.total(1) < 1.0);
        // (1 - 1e-16) - 1 is negative; DequeueValue clamps it.
        assert_eq!(totals.total(0), 0.0);
        totals.push(0, 2.0);
        assert_eq!(totals.sizes.len(), 1);
        assert_eq!(totals.total(1), 2.0);
    }

    #[test]
    fn readable_desired_size_and_pull_follow_the_size_algorithm() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};let c;const seen=[];
            const s=new ReadableStream({start(x){c=x}},{size(chunk){'use strict';seen.push([this,chunk,arguments.length]);return chunk.length},highWaterMark:10});
            check(c.desiredSize===10,'empty');c.enqueue('abc');check(c.desiredSize===7,'one chunk');
            c.enqueue('defgh');check(c.desiredSize===2,'two chunks');c.enqueue('ijklmn');check(c.desiredSize===-4,'over the mark');
            check(seen.length===3&&seen.every(x=>x[0]===undefined&&x[2]===1)&&seen[2][1]==='ijklmn','size called once per chunk');
            const r=s.getReader();check((await r.read()).value==='abc','first');check(c.desiredSize===-1,'dequeue subtracts the stored size');
            check((await r.read()).value==='defgh','second');check(c.desiredSize===4,'second dequeue');
            c.enqueue('');check(c.desiredSize===4,'zero size');
            check((await r.read()).value==='ijklmn','third');check((await r.read()).value==='','fourth');check(c.desiredSize===10,'drained');
            const pending=r.read();c.enqueue('direct');check(seen.length===4,'no size for a chunk taken by a pending read');
            check((await pending).value==='direct','pending read');check(c.desiredSize===10,'direct chunk is not queued');
            c.close();check(c.desiredSize===0,'closed');
            let k;const f=new ReadableStream({start(x){k=x}},{size(x){return x},highWaterMark:0});
            k.enqueue(1e-16);k.enqueue(1);check(k.desiredSize===-1,'rounded total');const fr=f.getReader();
            await fr.read();check(k.desiredSize===-(1-1e-16),'subtraction keeps the rounding');
            await fr.read();check(k.desiredSize===0,'a total below zero is clamped');
            let pulls=0;
            new ReadableStream({pull(x){pulls++;x.enqueue('data')}},{size(chunk){return chunk.length},highWaterMark:10});
            for(let i=0;i<40;i++)await Promise.resolve();check(pulls===3,'pull until the sizes reach the mark: '+pulls);
            let counted=0;
            new ReadableStream({pull(x){counted++;x.enqueue('data')}},{highWaterMark:3});
            for(let i=0;i<40;i++)await Promise.resolve();check(counted===3,'default size is one: '+counted);
            return 'ok';
        })()"#);
    }

    #[test]
    fn built_in_strategies_size_readable_and_writable_queues() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};let c;
            new ReadableStream({start(x){c=x}},new CountQueuingStrategy({highWaterMark:3}));
            c.enqueue('long chunk');c.enqueue(new Uint8Array(100));check(c.desiredSize===1,'count strategy');
            const s=new ReadableStream({start(x){c=x}},new ByteLengthQueuingStrategy({highWaterMark:16}));
            c.enqueue(new Uint8Array(10));check(c.desiredSize===6,'byte length');
            c.enqueue(new Uint16Array(4));check(c.desiredSize===-2,'byte length of a wider view');
            let thrown;try{c.enqueue('no byte length')}catch(e){thrown=e}
            check(thrown instanceof RangeError,'undefined byteLength is not a size');check(c.desiredSize===null,'errored');
            let read;try{await s.getReader().read()}catch(e){read=e}check(read===thrown,'stored error');
            const w=new WritableStream({},new ByteLengthQueuingStrategy({highWaterMark:16})).getWriter();
            w.write(new Uint8Array(10));check(w.desiredSize===6,'writable byte length');
            const counted=new WritableStream({},new CountQueuingStrategy({highWaterMark:4})).getWriter();
            counted.write(new Uint8Array(10));counted.write('x');check(counted.desiredSize===2,'writable count');
            const infinite=new ReadableStream({start(x){c=x}},{size(){return 5},highWaterMark:Infinity});
            c.enqueue(1);check(c.desiredSize===Infinity,'infinite mark');check((await infinite.getReader().read()).value===1,'readable');
            check(new WritableStream({},{highWaterMark:Infinity}).getWriter().desiredSize===Infinity,'infinite writable mark');
            return 'ok';
        })()"#);
    }

    #[test]
    fn strategy_conversion_rejects_bad_size_and_high_water_mark() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};
            const makers=[s=>new ReadableStream({},s),s=>new WritableStream({},s),s=>new TransformStream({},s),s=>new TransformStream({},undefined,s)];
            for(const make of makers){
                for(const size of ['text',1,null,{},true]){
                    let e;try{make({size})}catch(x){e=x}check(e instanceof TypeError,'size must be callable: '+String(size));
                    e=undefined;try{make({size,highWaterMark:-1})}catch(x){e=x}check(e instanceof TypeError,'size is converted before the mark is checked');
                }
                for(const highWaterMark of [-1,NaN,-Infinity]){
                    let e;try{make({size(){return 1},highWaterMark})}catch(x){e=x}check(e instanceof RangeError,'invalid mark '+highWaterMark);
                }
                const order=[];
                make({get highWaterMark(){order.push('mark');return 1},get size(){order.push('size');return undefined}});
                check(order.join()==='mark,size','member order: '+order.join());
                make({size(){return 1},highWaterMark:Infinity});make({size:undefined});make({highWaterMark:0});
            }
            const order=[];
            new TransformStream({},{get size(){order.push('writable');return undefined}},{get size(){order.push('readable');return undefined}});
            check(order.join()==='writable,readable','strategy order: '+order.join());
            let calls=0;const boom={boom:1};let e;
            try{new ReadableStream({},{get size(){throw boom}})}catch(x){e=x}check(e===boom,'size getter failure');
            new ReadableStream({type:'bytes'},{highWaterMark:4});
            e=undefined;try{new ReadableStream({type:'bytes'},{size(){calls++;return 1}})}catch(x){e=x}check(e!==undefined&&calls===0,'byte streams refuse a size');
            return 'ok';
        })()"#);
    }

    #[test]
    fn readable_size_failures_error_the_stream_and_reach_enqueue() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};
            for(const bad of [NaN,-1,Infinity,-Infinity,undefined,'text']){
                let c;const s=new ReadableStream({start(x){c=x}},{size(){return bad},highWaterMark:4});
                let e;try{c.enqueue('a')}catch(x){e=x}check(e instanceof RangeError,'invalid size '+String(bad));
                check(c.desiredSize===null,'errored');let read;try{await s.getReader().read()}catch(x){read=x}check(read===e,'stored error');
                let again;try{c.enqueue('b')}catch(x){again=x}check(again instanceof TypeError,'no enqueue after the failure');
            }
            const boom={boom:1};let c,calls=0;
            const s=new ReadableStream({start(x){c=x}},{size(){calls++;throw boom},highWaterMark:4});
            const r=s.getReader();const pending=r.read();c.enqueue('direct');check(calls===0,'pending read skips size');
            check((await pending).value==='direct','direct chunk');
            let e;try{c.enqueue('a')}catch(x){e=x}check(e===boom&&calls===1,'size exception reaches enqueue');
            for(const p of [r.read(),r.closed]){let x;try{await p}catch(y){x=y}check(x===boom,'stream errored with the exception')}
            let d;new ReadableStream({start(x){d=x}},{size(){return {valueOf(){throw boom}}}});
            e=undefined;try{d.enqueue('a')}catch(x){e=x}check(e===boom,'number conversion failure');check(d.desiredSize===null,'conversion failure errors');
            return 'ok';
        })()"#);
    }

    #[test]
    fn readable_size_may_reenter_the_stream() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};
            let c,nested=false;
            const s=new ReadableStream({start(x){c=x}},{size(chunk){if(!nested){nested=true;c.enqueue('b')}return chunk==='a'?2:3},highWaterMark:10});
            c.enqueue('a');check(c.desiredSize===5,'both sizes counted');const r=s.getReader();
            check((await r.read()).value==='b','nested enqueue is queued first');check(c.desiredSize===8,'nested size removed');
            check((await r.read()).value==='a','outer enqueue follows');check(c.desiredSize===10,'drained');
            let d;const closing=new ReadableStream({start(x){d=x}},{size(){d.close();return 1},highWaterMark:Infinity});
            d.enqueue('a');check(d.desiredSize===0,'closed inside size');
            const cr=closing.getReader();check((await cr.read()).done,'chunk after close is unreadable');await cr.closed;
            let f;const kept=new ReadableStream({start(x){f=x}},{size(chunk){if(chunk==='last')f.close();return 1},highWaterMark:Infinity});
            f.enqueue('first');f.enqueue('last');const kr=kept.getReader();
            check((await kr.read()).value==='first','queued before close');check((await kr.read()).value==='last','queued during close');check((await kr.read()).done,'then closed');
            let g;const reason={reason:1};const erroring=new ReadableStream({start(x){g=x}},{size(){g.error(reason);return 1},highWaterMark:Infinity});
            g.enqueue('a');check(g.desiredSize===null,'errored inside size');
            let e;try{await erroring.getReader().read()}catch(x){e=x}check(e===reason,'error from inside size');
            let h,reader,inner;const reading=new ReadableStream({start(x){h=x}},{size(){inner=reader.read();return 1},highWaterMark:Infinity});
            reader=reading.getReader();h.enqueue('a');check(h.desiredSize===Infinity,'infinite');
            check((await reader.read()).value==='a','chunk queued behind the read made by size');
            h.enqueue('b');check((await inner).value==='b','read made inside size is served next');
            return 'ok';
        })()"#);
    }

    #[test]
    fn writable_desired_size_and_backpressure_follow_the_size_algorithm() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};let finish;const seen=[];
            const w=new WritableStream({write(){return new Promise(r=>finish=r)}},{size(chunk){'use strict';seen.push([this,chunk,arguments.length]);return chunk.length},highWaterMark:10}).getWriter();
            await w.ready;check(w.desiredSize===10,'empty');
            const a=w.write('abcd');check(w.desiredSize===6,'in-flight chunk stays counted');
            const ready=w.ready;await ready;
            const b=w.write('efghij');check(w.desiredSize===0,'at the mark');check(w.ready!==ready,'backpressure');
            let relieved=false;w.ready.then(()=>relieved=true);for(let i=0;i<6;i++)await Promise.resolve();check(!relieved,'ready pending');
            check(seen.length===2&&seen.every(x=>x[0]===undefined&&x[2]===1)&&seen[1][1]==='efghij','size called once per write');
            finish();await a;check(w.desiredSize===4,'dequeue subtracts the stored size');await w.ready;check(relieved,'ready after dequeue');
            const c=w.write('');check(w.desiredSize===4,'zero size');
            finish();await b;finish();await c;check(w.desiredSize===10,'drained');
            await w.close();check(w.desiredSize===0,'closed');check(seen.length===3,'no size for close');
            return 'ok';
        })()"#);
    }

    #[test]
    fn writable_size_failures_reject_the_write_and_error_the_stream() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};
            for(const started of [false,true])for(const bad of [NaN,-1,Infinity,undefined]){
                let writes=0;const w=new WritableStream({write(){writes++}},{size(){return bad},highWaterMark:4}).getWriter();
                if(started)await w.ready,await Promise.resolve();
                let e;try{await w.write('a')}catch(x){e=x}check(e instanceof RangeError,'invalid size '+String(bad));
                check(w.desiredSize===null,'errored');check(writes===0,'sink never sees the chunk');
                for(const p of [w.closed,w.write('b')]){let x;try{await p}catch(y){x=y}check(x===e,'stored error')}
            }
            const boom={boom:1};let calls=0;
            const w=new WritableStream({},{size(){calls++;throw boom},highWaterMark:4}).getWriter();
            let e;try{await w.write('a')}catch(x){e=x}check(e===boom,'size exception rejects the write');
            e=undefined;try{await w.closed}catch(x){e=x}check(e===boom,'stream errored with the exception');
            e=undefined;try{await w.write('b')}catch(x){e=x}check(e===boom&&calls===1,'no size once errored');
            return 'ok';
        })()"#);
    }

    #[test]
    fn writable_size_may_reenter_the_stream() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};
            const chunks=[];let w,inner;
            w=new WritableStream({write(chunk){chunks.push(chunk)}},{size(chunk){if(chunk==='a')inner=w.write('b');return 2},highWaterMark:10}).getWriter();
            await w.ready;const outer=w.write('a');check(w.desiredSize===6,'both sizes counted');
            await inner;await outer;check(chunks.join()==='b,a','nested write is queued first');check(w.desiredSize===10,'drained');
            let closer;closer=new WritableStream({},{size(){closer.close();return 1}}).getWriter();
            let e;try{await closer.write('a')}catch(x){e=x}check(e instanceof TypeError,'write after close inside size');await closer.closed;
            let controller,failing;const reason={reason:1};
            failing=new WritableStream({start(x){controller=x}},{size(){controller.error(reason);return 1}}).getWriter();
            e=undefined;try{await failing.write('a')}catch(x){e=x}check(e===reason,'error inside size rejects the write');
            e=undefined;try{await failing.closed}catch(x){e=x}check(e===reason,'errored');
            let aborter;const abort={abort:1};aborter=new WritableStream({},{size(){aborter.abort(abort);return NaN}}).getWriter();
            e=undefined;try{await aborter.write('a')}catch(x){e=x}check(e===abort,'abort inside size wins over the invalid size');
            return 'ok';
        })()"#);
    }

    #[test]
    fn transform_sides_use_their_own_size_algorithms() {
        run(r#"(async()=>{
            const check=(x,m)=>{if(!x)throw Error(m)};let c;
            const t=new TransformStream({start(x){c=x}},{size(chunk){return chunk.length},highWaterMark:10},{size(chunk){return chunk.length*2},highWaterMark:8});
            const w=t.writable.getWriter(),r=t.readable.getReader();await w.ready;
            check(w.desiredSize===10&&c.desiredSize===8,'empty');
            await w.write('ab');check(c.desiredSize===4,'readable size');check(w.desiredSize===10,'writable drained');
            await w.write('cd');check(c.desiredSize===0,'readable at the mark');
            let third=false;const p=w.write('efg').then(()=>third=true);for(let i=0;i<8;i++)await Promise.resolve();
            check(!third,'readable backpressure holds the write');check(w.desiredSize===7,'held chunk counted on the writable side');
            check((await r.read()).value==='ab','first');await p;check(c.desiredSize===-2,'third chunk queued');check(w.desiredSize===10,'writable drained again');
            check((await r.read()).value==='cd','second');check(c.desiredSize===2,'dequeue');
            for(const bad of [NaN,-1,Infinity]){
                const t=new TransformStream({},{size(){return bad}}),w=t.writable.getWriter(),r=t.readable.getReader();
                let e;try{await w.write('a')}catch(x){e=x}check(e instanceof RangeError,'invalid writable size');
                let read;try{await r.read()}catch(x){read=x}check(read===e,'readable side errored');
                let d;const u=new TransformStream({start(x){d=x}},undefined,{size(){return bad},highWaterMark:4});
                let thrown;try{d.enqueue('a')}catch(x){thrown=x}check(thrown instanceof RangeError,'invalid readable size');
                check(d.desiredSize===null,'readable errored');
                let write;try{await u.writable.getWriter().write('a')}catch(x){write=x}check(write===thrown,'writable side errored');
            }
            const boom={boom:1};let d;const u=new TransformStream({start(x){d=x}},undefined,{size(){d.error(boom);throw {other:1}},highWaterMark:4});
            let thrown;try{d.enqueue('a')}catch(x){thrown=x}check(thrown===boom,'enqueue throws the stored error of the readable side');
            return 'ok';
        })()"#);
    }
}
