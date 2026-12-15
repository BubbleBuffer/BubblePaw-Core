// Native functions are enclosed, never installed on the global object. Cell
// helpers capture their execution ID: saved callbacks cannot emit as a later
// cell. The descriptor-based state preview does not call getters/toJSON.
pub(super) const BOOTSTRAP: &str = r#"(function(enqueue, emit) {
 'use strict';
 const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
 const parse = JSON.parse, stringify = JSON.stringify, descriptors = Object.getOwnPropertyDescriptors;
 const keys = Object.keys, create = Object.create, freeze = Object.freeze;
 const ownKeys = Reflect.ownKeys, getPrototype = Object.getPrototypeOf, setPrototype = Object.setPrototypeOf;
 const objectPrototype = Object.prototype, arrayPrototype = Array.prototype, isArray = Array.isArray;
 const slice = Function.prototype.call.bind(String.prototype.slice), finite = Number.isFinite;
 const trimEnd = Function.prototype.call.bind(String.prototype.trimEnd), endsWith = Function.prototype.call.bind(String.prototype.endsWith);
 const state = create(null), pending = new Map(), identities = new WeakMap();
 let identitySerial = 0, resetSerial = 0, beforeState;
 const identity = value => {
   if (value === undefined) return 0;
   if (!identities.has(value)) identities.set(value,++identitySerial);
   return identities.get(value);
 };
 Object.defineProperty(state,'reset',{value:()=>{
   const ds=descriptors(state), names=ownKeys(ds).filter(key=>key!=='reset');
   for (const key of names) if (!ds[key].configurable)
     throw new TypeError('state.reset cannot clear a non-configurable property; no keys were deleted');
   for (const key of names) delete state[key];
   resetSerial++;
 }});
 function stateSnapshot() {
   let remaining=2048, limited=false;
   const ancestors=new Set();
   function capture(value,depth) {
     const type=typeof value;
     if (--remaining<0 || depth>16) { limited=true; return ['limited',type]; }
     if (value===null || (type!=='object' && type!=='function')) return [type,value];
     const id=identity(value);
     if (ancestors.has(value)) return ['cycle',id];
     const prototype=getPrototype(value);
     if (prototype!==null && prototype!==objectPrototype && prototype!==arrayPrototype) limited=true;
     ancestors.add(value);
     const ds=descriptors(value), names=ownKeys(ds), entries=[];
     if (names.length>64) limited=true;
     for (let i=0;i<names.length && i<64;i++) { const key=names[i];
       const d=ds[key];
       entries.push([key,d.configurable,d.enumerable,d.writable,
         'value' in d ? capture(d.value,depth+1) : ['accessor',identity(d.get),identity(d.set)]]);
     }
     ancestors.delete(value);
     return [type,id,names.length,entries];
   }
   const ds=descriptors(state), names=ownKeys(ds).filter(key=>key!=='reset'), entries=new Map();
   if (names.length>64) limited=true;
   for (let i=0;i<names.length && i<64;i++) { const key=names[i];
     const d=ds[key];
     entries.set(key,[d.configurable,d.enumerable,d.writable,
       'value' in d ? capture(d.value,0) : ['accessor',identity(d.get),identity(d.set)]]);
   }
   return {entries,limited,names:new Set(names),reset:resetSerial};
 }
 function sameSnapshot(a,b) {
   if (Object.is(a,b)) return true;
   if (!isArray(a) || !isArray(b) || a.length!==b.length) return false;
   for (let i=0;i<a.length;i++) if (!sameSnapshot(a[i],b[i])) return false;
   return true;
 }
 function stateNotices() {
   const after=stateSnapshot(), changes=[];
   const label=key=>{
     if (typeof key==='symbol') return 'state[symbol]';
     const short=slice(key,0,80);
     return (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(short) ? 'state.'+short : 'state['+stringify(short)+']')+(key.length>80?' (key truncated)':'');
   };
   if (beforeState.reset!==after.reset) changes.push('state reset');
   for (const [key,value] of after.entries) {
     if (!beforeState.names.has(key)) changes.push(label(key)+' added');
     else if (beforeState.entries.has(key) && !sameSnapshot(value,beforeState.entries.get(key))) changes.push(label(key)+' changed');
   }
   for (const key of beforeState.entries.keys()) if (!after.names.has(key)) changes.push(label(key)+' deleted');
   if (beforeState.limited || after.limited) changes.push('state observation limited; some nested or additional key changes may be unobserved');
   return stringify(changes);
 }
 // Experimental: keep interpolation values separate until Rust validates the
 // argument placement and chooses the host's command encoding. Raw template
 // text preserves shell backslashes instead of applying JS string escapes.
 const cmd = (parts, ...values) => {
   if (!Array.isArray(parts) || !Array.isArray(parts.raw) || parts.length !== values.length + 1)
     throw new TypeError('cmd must be used as a tagged template');
   const args = values.map(value => {
     const type = typeof value;
     if (type !== 'string' && type !== 'boolean' && !(type === 'number' && finite(value)))
       throw new TypeError('cmd substitutions must be strings, finite numbers, or booleans');
     return String(value);
   });
   return freeze({parts:freeze(Array.from(parts.raw)),values:freeze(args)});
 };
 let serial = 0;
 function call(execution, name, args) {
   const id = String(++serial);
   return new Promise((resolve,reject) => {
     pending.set(id,{resolve,reject});
     try { enqueue(execution,id,name,stringify(args === undefined ? {} : args)); }
     catch(e) { pending.delete(id); reject(e); }
   });
 }
 return {
   execute(execution, code, encodedNames) {
     beforeState=stateSnapshot();
     const exposed = create(null);
     for (const name of parse(encodedNames)) exposed[name] = args => call(execution,name,args);
     exposed.$search = (query, options) => call(execution,'#search',{query, limit: options === undefined || options === null ? undefined : options.limit});
     exposed.$list = () => call(execution,'#list',{});
     // Enumerated properties are the effective capability snapshot. An
     // explicitly requested hidden/unknown target still reaches the common
     // dispatcher, so every execution adapter returns the same policy error.
     const tools = new Proxy(freeze(exposed), {get(target,name) {
       if (Object.prototype.hasOwnProperty.call(target,name)) return target[name];
       if (typeof name !== 'string' || name === 'then' || name === 'js' || name === 'tool_search' || name === 'call_tool') return undefined;
       return args => call(execution,name,args);
     }});
     const text = value => emit(execution,stringify({type:'text',text:String(value)}));
     const file = args => call(execution,'#file',args);
     const image = args => call(execution,'#image',args);
     const wait = args => call(execution,'wait',args);
     const log = (...args) => {
       const line = args.map(value => typeof value === 'string' ? value :
         (stringify(value) ?? 'undefined')).join(' ');
       emit(execution,stringify({type:'log',text:line.length > 16384 ? null : line}));
     };
     const console = freeze({log,info:log,warn:log,error:log});
     const parameters = ['state','tools','text','file','image','wait','cmd','console'];
     let body, bodyError;
     // Validate without injected parameters, then give the user body its own
     // function scope. Locals may shadow helpers; saved closures still capture
     // this cell's helpers and cannot acquire a later cell's authority.
     try {
       new AsyncFunction(code);
       body = new AsyncFunction(...parameters,'return (async function() {\n'+code+'\n})();');
     }
     catch(e) { if (!(e instanceof SyntaxError)) throw e; bodyError = e; }
     // Validate the unwrapped source before trying a return wrapper. An extra
     // closing parenthesis must never escape the wrapper and skip later code.
     let sourceValid = !!body;
     if (!sourceValid) {
       try { new AsyncFunction('void '+code); sourceValid = true; }
       catch(e) { if (!(e instanceof SyntaxError)) throw e; }
     }
     if (!sourceValid) throw bodyError;
     let expression = trimEnd(code);
     if (endsWith(expression,';')) expression = slice(expression,0,-1);
     let cell = body;
     try { cell = new AsyncFunction(...parameters,'return (\n'+expression+'\n);'); }
     catch(e) { if (!(e instanceof SyntaxError)) throw e; if (!body) throw bodyError; }
     return cell(state,tools,text,file,image,wait,cmd,console);
   },
   encodeResult(value) {
     if (value === undefined) return '';
     const ancestors = new Set(); let nodes = 0;
     const invalid = detail => { throw new TypeError('JS return value must be JSON-compatible: '+detail); };
     function copy(value, depth) {
       if (++nodes > 100000 || depth > 128) invalid('structure limit exceeded');
       if (value === null || typeof value === 'string' || typeof value === 'boolean') return value;
       if (typeof value === 'number') { if (!finite(value)) invalid('non-finite number'); return value; }
       if (typeof value !== 'object') invalid(typeof value);
       if (ancestors.has(value)) invalid('cyclic object');
       const array = isArray(value), prototype = getPrototype(value);
       if (prototype !== (array ? arrayPrototype : objectPrototype) && prototype !== null) invalid('unsupported object type');
       const ds = descriptors(value), names = ownKeys(ds);
       if (names.some(key => typeof key === 'symbol')) invalid('symbol property');
       ancestors.add(value);
       const result = array ? setPrototype([],null) : create(null);
       if (array) {
         const length = ds.length.value;
         if (length > 100000 || names.length !== length + 1) invalid('sparse array or extra array properties');
         for (let i=0; i<length; i++) {
           const d = ds[String(i)];
           if (!d || !('value' in d)) invalid('array accessor or hole');
           result[i] = copy(d.value,depth+1);
         }
       } else {
         for (const key of names) {
           if (value===state && key==='reset') continue;
           const d = ds[key];
           if (!('value' in d) || !d.enumerable) invalid('accessor or non-enumerable property');
           if (d.value === undefined) {
             // Omission still consumes the same traversal/depth budget.
             if (++nodes > 100000 || depth + 1 > 128) invalid('structure limit exceeded');
             continue;
           }
           result[key] = copy(d.value,depth+1);
         }
       }
       ancestors.delete(value);
       return result;
     }
     return stringify(copy(value,0));
   },
   stateNotices,
   resolve(id, ok, encoded) {
     const p = pending.get(id); if (!p) return;
     pending.delete(id);
     if (ok) p.resolve(parse(encoded)); else p.reject(new Error(encoded));
   },
   inspect() {
     const ds = descriptors(state), names = keys(ds).filter(key=>key!=='reset'); let entries = '', bytes = 0;
     for (let i=0; i<names.length && i<64; i++) { const key = names[i];
       const d = ds[key], t = 'value' in d ? typeof d.value : 'accessor';
       let s = '{"key":'+stringify(slice(key,0,128))+',"type":'+stringify(t);
       if (t==='string') s += ',"preview":'+stringify(slice(d.value,0,160));
       else if (t==='number' && finite(d.value)) s += ',"preview":'+stringify(d.value);
       else if (t==='boolean' || (t==='object' && d.value===null)) s += ',"preview":'+stringify(d.value);
       s += '}'; bytes += s.length; if(bytes > 16384) break; entries += (entries ? ',' : '')+s;
     }
     return '['+entries+']';
   }
 };
})"#;
