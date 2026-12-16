// The host half of a script world. Evaluated once in every context, before any rule, with the one native function and
// the world's pattern cache bound. It takes its own references to the built-ins it uses, removes the clock and the random
// source the engine's base objects carry, keeps each pattern a rule builds from text compiled once per world, and hands
// Rust three functions. No rule ever sees `native`.
(function (native, regexpCacheMax) {
  "use strict";
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  const freeze = Object.freeze;
  const keys = Object.keys;
  const create = Object.create;
  const isArray = Array.isArray;
  function deepFreeze(value) {
    if (value !== null && typeof value === "object") {
      if (isArray(value)) {
        for (let i = 0; i < value.length; i++) deepFreeze(value[i]);
      } else {
        const names = keys(value);
        for (let i = 0; i < names.length; i++) deepFreeze(value[names[i]]);
      }
      freeze(value);
    }
    return value;
  }
  // The facts this world has been handed in this hook call, in the order it came to hold them. A fact held here
  // comes back from Rust as its place in that order and not as its text again, so the second rule of a chain to ask
  // for the call's shell reading pays for the ask and not for the reading. Rust still sees every ask: what a rule
  // may ask is decided there, per rule. Every ask tells Rust how many facts are held, and Rust counts a fact as held
  // only once that number has moved: a text that was handed over and never became a value (the script was out of
  // stack, and caught it) is handed over again, never mistaken for another fact. No prototype is behind `held`, so
  // nothing a rule does to one can change what the next rule is handed.
  let held = create(null);
  let count = 0;
  const host = freeze({
    fact(name, ...rest) {
      // The contract is `fact(name, ...args)` (host.d.ts `FactTable`): none, one, or several. None and one pass the
      // value as it is; several pass an array, which is what a multi-arg fact's reader reads (`pane.target` wants
      // `[program, words]`, `ownerwords.find` wants `[span, transcript]`). A single argument that HAPPENS to be an array
      // is the same array, so a fact whose one argument is a list (`pkill.reach`'s argv) is unchanged.
      const args = rest.length === 0 ? "null" : rest.length === 1 ? stringify(rest[0]) : stringify(rest);
      const got = native("" + name, args, count);
      if (typeof got === "number") return held[got];
      const value = deepFreeze(parse(got));
      held[count] = value;
      count += 1;
      return value;
    },
  });
  // Capture Promise.prototype before removing globalThis.Promise (still reachable via async functions).
  const PromiseProto = typeof globalThis.Promise === "function" ? globalThis.Promise.prototype : null;
  // Nothing in a rule's world tells the time or rolls a die. Date and performance are never added by the host; these
  // are what the base objects and the module machinery bring with them.
  delete Math.random;
  delete globalThis.Promise;
  delete globalThis.queueMicrotask;
  // A pattern a rule builds from text (`new RegExp(source, flags)`: a setting's pattern, said-done's `pyRe`) is
  // compiled once per world and copied after: a copy of a compiled RegExp shares its compiled program, and is a new
  // object with its own lastIndex, as a fresh construction is. 12-06, duty 6: said-done compiled its eight setting
  // patterns, each \b a pair of Unicode lookarounds, on every Stop: ~50 ms of the Stop's 57 ms CPU (fab job
  // job_a6832361294b74a660731ed7). Bounded by `hooks.rulehost.regexp_cache_max` patterns a world, emptied when full; a
  // source that does not compile throws as it always did, and is not kept. Anything but a text source and text flags (a
  // RegExp to copy, a subclass's construction) goes to the built-in unchanged.
  const BuiltinRegExp = RegExp;
  const construct = Reflect.construct;
  const apply = Reflect.apply;
  const MapC = Map;
  const mapGet = Map.prototype.get;
  const mapSet = Map.prototype.set;
  const cacheMax = typeof regexpCacheMax === "number" && regexpCacheMax > 0 ? regexpCacheMax : 0;
  let compiledBy = construct(MapC, []);
  let compiledCount = 0;
  function compiledOnce(source, flags) {
    let byText = apply(mapGet, compiledBy, [flags]);
    let template = byText === undefined ? undefined : apply(mapGet, byText, [source]);
    if (template === undefined) {
      template = construct(BuiltinRegExp, [source, flags]);
      if (compiledCount >= cacheMax) {
        compiledBy = construct(MapC, []);
        compiledCount = 0;
        byText = undefined;
      }
      if (byText === undefined) {
        byText = construct(MapC, []);
        apply(mapSet, compiledBy, [flags, byText]);
      }
      apply(mapSet, byText, [source, template]);
      compiledCount += 1;
    }
    return construct(BuiltinRegExp, [template]);
  }
  const KeptRegExp = function RegExp(pattern, flags) {
    const ours = new.target === undefined || new.target === KeptRegExp;
    if (cacheMax > 0 && ours && typeof pattern === "string" && (flags === undefined || typeof flags === "string")) {
      return compiledOnce(pattern, flags === undefined ? "" : flags);
    }
    if (new.target === undefined) return apply(BuiltinRegExp, undefined, [pattern, flags]);
    return construct(BuiltinRegExp, [pattern, flags], ours ? BuiltinRegExp : new.target);
  };
  // hooks.rulehost.regexp_cache_max 0 is the rollback: the built-in RegExp stays the world's, unwrapped, as before the cache.
  if (cacheMax > 0) {
    KeptRegExp.prototype = BuiltinRegExp.prototype;
    Object.defineProperty(KeptRegExp, "prototype", { writable: false });
    Object.defineProperty(globalThis, "RegExp", { value: KeptRegExp, writable: true, enumerable: false, configurable: true });
  }
  // What one hook call may not leave to the next in a world kept between calls. The global object is put back to
  // what it holds now at each call's start: a name a call added is deleted, a name it replaced or deleted is defined
  // again. The shared built-ins are checked, not repaired: a call that added a name to one, removed one, or
  // replaced a value in one leaves a world `reset` reports dirty, and the host drops it and makes a new one. Every
  // built-in this uses is taken here, before any rule runs.
  const ownKeys = Reflect.ownKeys;
  const describe = Object.getOwnPropertyDescriptor;
  const define = Object.defineProperty;
  const remove = Reflect.deleteProperty;
  const getProto = Object.getPrototypeOf;
  const is = Object.is;
  const globalProto = getProto(globalThis);
  const globalNames = ownKeys(globalThis);
  const globalWas = [];
  const globalValues = [];
  const isGlobal = create(null);
  for (let i = 0; i < globalNames.length; i++) {
    globalWas[i] = describe(globalThis, globalNames[i]);
    globalValues[i] = globalThis[globalNames[i]];
    isGlobal[globalNames[i]] = true;
  }
  const ACCESSOR = create(null);
  const watched = [];
  const watch = (obj) => {
    if (obj !== null && obj !== undefined && (typeof obj === "object" || typeof obj === "function") && watched.indexOf(obj) < 0) {
      watched.push(obj);
    }
  };
  for (const obj of [
    Object, Object.prototype, Function, Function.prototype, Array, Array.prototype, String, String.prototype,
    Number, Number.prototype, Boolean, Boolean.prototype, Symbol, Symbol.prototype,
    RegExp, BuiltinRegExp, RegExp.prototype, Map, Map.prototype, Set, Set.prototype,
    Error, Error.prototype, TypeError, TypeError.prototype, RangeError, RangeError.prototype,
    SyntaxError, SyntaxError.prototype, ReferenceError, ReferenceError.prototype,
    URIError, URIError.prototype, EvalError, EvalError.prototype,
    JSON, Math, Reflect, PromiseProto,
    getProto([][Symbol.iterator]()), getProto(getProto([][Symbol.iterator]())),
    getProto(construct(MapC, [])[Symbol.iterator]()), getProto(construct(Set, [])[Symbol.iterator]()),
    getProto(""[Symbol.iterator]()),
    getProto(async function () {}), getProto(function* () {}),
  ]) {
    watch(obj);
  }
  for (const name of ["AggregateError", "WeakMap", "WeakSet", "ArrayBuffer", "Uint8Array", "DataView", "Proxy"]) {
    const ctor = globalThis[name];
    if (ctor !== undefined) {
      watch(ctor);
      watch(ctor.prototype);
      if (name === "Uint8Array" && ctor.prototype) watch(getProto(ctor.prototype));
    }
  }
  const watchedProtos = [];
  const watchedNames = [];
  const watchedValues = [];
  const watchedGetters = [];
  const watchedSetters = [];
  for (let w = 0; w < watched.length; w++) {
    watchedProtos[w] = getProto(watched[w]);
    const names = ownKeys(watched[w]);
    const values = [];
    const getters = [];
    const setters = [];
    for (let i = 0; i < names.length; i++) {
      const was = describe(watched[w], names[i]);
      if (was.get === undefined && was.set === undefined) {
        values[i] = was.value;
        getters[i] = undefined;
        setters[i] = undefined;
      } else {
        values[i] = ACCESSOR;
        getters[i] = was.get;
        setters[i] = was.set;
      }
    }
    watchedNames[w] = names;
    watchedValues[w] = values;
    watchedGetters[w] = getters;
    watchedSetters[w] = setters;
  }
  return freeze({
    // A kept world is made ready for the next hook call: true when it is as the prelude left it, false when it cannot
    // be made so (the host drops it).
    reset() {
      try {
        if (getProto(globalThis) !== globalProto) return false;
        const now = ownKeys(globalThis);
        for (let i = 0; i < now.length; i++) {
          if (isGlobal[now[i]] !== true && !remove(globalThis, now[i])) return false;
        }
        // A name whose value moved, or that is gone, is defined again as it was. Read by value, so the sweep makes no
        // object: a call that only changed a global's attributes, keeping its value, is not seen here.
        for (let i = 0; i < globalNames.length; i++) {
          if (!is(globalThis[globalNames[i]], globalValues[i])) define(globalThis, globalNames[i], globalWas[i]);
        }
        for (let w = 0; w < watched.length; w++) {
          const object = watched[w], names = watchedNames[w], values = watchedValues[w];
          if (getProto(object) !== watchedProtos[w]) return false;
          const has = ownKeys(object);
          if (has.length !== names.length) return false;
          const getters = watchedGetters[w], setters = watchedSetters[w];
          for (let i = 0; i < names.length; i++) {
            if (has[i] !== names[i]) return false;
            if (values[i] === ACCESSOR) {
              const cur = describe(object, names[i]);
              if (cur === undefined || !is(cur.get, getters[i]) || !is(cur.set, setters[i])) return false;
            } else if (!is(object[names[i]], values[i])) {
              return false;
            }
          }
        }
        return true;
      } catch (e) {
        return false;
      }
    },
    // One hook call begins: its scalars, and no fact held yet. The command text arrives as a string of its own.
    scalars(json, command) {
      held = create(null);
      count = 0;
      const all = parse(json);
      all.command = command;
      return deepFreeze(all);
    },
    call(judge, scalars) {
      const said = judge(scalars, host);
      return said === undefined ? undefined : stringify(said);
    },
  });
})
