// TS SDK smoke test: decode the accounts the Python smoke test left on the local validator and check fastDepth.
import { Connection, PublicKey } from "@solana/web3.js";
import * as et from "./solator";
(async () => {
  const [fast, slab, user, market] = process.argv.slice(2).map((k) => new PublicKey(k));
  const c = new Connection("http://127.0.0.1:8899", "confirmed");
  const [fb, sl, u, m] = await Promise.all([fast, slab, user, market].map((k) => c.getAccountInfo(k).then((a) => a!.data as Buffer)));
  const f = et.decodeFastBook(fb); const mk = et.decodeMarket(m); const slot = await c.getSlot();
  const depth = et.fastDepth(f, new Map([[slab.toBase58(), sl]]), slot, Number(mk.markPx || mk.oraclePx));
  const usr = et.decodeUser(u);
  console.log(JSON.stringify({ makers: f.makers.length, fills: String(f.fills), depth, cash: String(usr.cash), pos: usr.positions.map((p) => String(p.base)) }));
  const ix = et.takeFast(new PublicKey(Buffer.alloc(32, 1)), usr.authority, user, market, fast, [slab], et.SIDE_BID, 101000, 5);
  if (ix.data.length !== 20 || ix.keys.length !== 5) throw new Error("takeFast layout");
  const q = et.slabQuote(new PublicKey(Buffer.alloc(32, 1)), usr.authority, slab, [[et.quoteIndex(0, 1, 0), 100010, 7]]);
  if (q.data.length !== 11) throw new Error("slabQuote layout");
  console.log("TS SDK OK");
})().catch((e) => { console.error(e); process.exit(1); });
