// node tests/wasm-diff.js ABI REF.wasm MINE.wasm [trials] [filter]   (TOL=x allows a relative difference)
// Calls every export of both modules with the same inputs and compares results and buffers.
const fs = require("fs")
const [abiPath, refPath, minePath, trialsArg, filter] = process.argv.slice(2)
const trials = +(trialsArg || 20)
const abi = fs.readFileSync(abiPath, "utf8").trim().split("\n").map(l => { const [n, p, r] = l.split("|"); return { n, ps: p ? p.split(",") : [], r } })
const inst = p => new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(p)), {}).exports
const A = inst(refPath), B = inst(minePath)
let seed = 12345
const rnd = () => { seed = (seed * 1103515245 + 12345) >>> 0; return seed / 4294967296 }
const pick = a => a[Math.floor(rnd() * a.length)]
const elem = { f32: [4, Float32Array], f64: [8, Float64Array], u8: [1, Uint8Array], i8: [1, Int8Array], u16: [2, Uint16Array], i16: [2, Int16Array], u32: [4, Uint32Array], i32: [4, Int32Array], u64: [8, BigUint64Array], i64: [8, BigInt64Array] }
function scalar(t) {
  if (t === "f32" || t === "f64") return pick([0, 1, 0.5, 0.25, 2, 48000, 44100, -1, rnd(), rnd() * 2, rnd() * 100, rnd() * 1000, 60, 0.016])
  if (t === "bool") return pick([0, 1])
  if (t === "u64" || t === "i64") return BigInt(pick([0, 1, 2, 7, Math.floor(rnd() * 100)]))
  return pick([0, 1, 2, 3, 5, 7, Math.floor(rnd() * 16), Math.floor(rnd() * 100), Math.floor(rnd() * 5000)])
}
function fill(arr, t) {
  const mode = pick(["zero", "unit", "small", "big"])
  for (let i = 0; i < arr.length; i++) {
    if (mode === "zero") continue
    if (t === "f32" || t === "f64") arr[i] = mode === "unit" ? rnd() * 2 - 1 : mode === "small" ? rnd() : rnd() * 1000
    else if (arr instanceof BigUint64Array || arr instanceof BigInt64Array) arr[i] = BigInt(Math.floor(rnd() * (mode === "big" ? 1e6 : 8)))
    else arr[i] = Math.floor(rnd() * (mode === "big" ? 255 : 4))
  }
}
const same = (x, y) => (Number.isNaN(x) && Number.isNaN(y)) || x === y || (typeof x === "number" && Math.abs(x - y) <= TOL * Math.max(1, Math.abs(x)))
const TOL = +(process.env.TOL ?? 0)
let fails = 0, worst = {}
for (const f of abi) {
  if (filter && !f.n.includes(filter)) continue
  let ok = 0, bad = 0, traps = 0, msg = ""
  for (let k = 0; k < trials; k++) {
    // one input set
    const plan = f.ps.map(p => {
      const m = p.match(/\[(\w+)\]/)
      if (!m) return { t: p, v: scalar(p) }
      const [size, T] = elem[m[1]]
      const len = pick([0, 1, 4, 16, 64, 256, 1024, 4096, 20000])
      const data = new T(len); fill(data, m[1])
      return { t: m[1], slice: true, size, T, data }
    })
    const run = X => {
      const args = [], bufs = []
      for (const a of plan) {
        if (!a.slice) { args.push(a.v); continue }
        const bytes = Math.max(a.data.length * a.size, 1)
        const ptr = X.blood_alloc(bytes, 8)
        new a.T(X.memory.buffer, ptr, a.data.length).set(a.data)
        args.push(ptr, a.data.length); bufs.push([ptr, a])
      }
      let r, trap = null
      try { r = X[f.n](...args) } catch (e) { trap = String(e.message) }
      const outs = bufs.map(([ptr, a]) => Array.from(new a.T(X.memory.buffer, ptr, a.data.length)))
      for (const [ptr, a] of bufs) X.blood_free(ptr, Math.max(a.data.length * a.size, 1))
      return { r, trap, outs }
    }
    const x = run(A), y = run(B)
    if (x.trap || y.trap) {
      if (!!x.trap === !!y.trap) { traps++; continue }
      bad++; msg = msg || `trap mismatch: ref ${x.trap} mine ${y.trap} args ${JSON.stringify(plan.map(a => a.slice ? `[${a.t};${a.data.length}]` : a.v), (k, v) => typeof v === "bigint" ? v.toString() : v)}`
      continue
    }
    let good = same(Number(x.r), Number(y.r))
    let where = good ? "" : `ret ${x.r} vs ${y.r}`
    let maxd = 0
    x.outs.forEach((o, i) => o.forEach((v, j) => {
      const w = y.outs[i][j]
      if (!same(Number(v), Number(w))) { if (good) where = `buf${i}[${j}] ${v} vs ${w}`; good = false; maxd = Math.max(maxd, Math.abs(Number(v) - Number(w))) }
    }))
    if (good) ok++
    else { bad++; msg = msg || where + ` maxdiff ${maxd} args ${JSON.stringify(plan.map(a => a.slice ? `[${a.t};${a.data.length}]` : a.v), (k, v) => typeof v === "bigint" ? v.toString() : v)}` }
  }
  if (bad) fails++
  console.log(`${bad ? "DIFF" : "ok  "} ${f.n}: ${ok} same, ${traps} both trap, ${bad} differ ${msg}`)
}
console.log(fails ? `${fails} exports differ` : "all exports agree")
process.exitCode = fails ? 1 : 0
