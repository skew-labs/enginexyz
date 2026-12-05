// Instruction encoders from spec offsets (shared by bot, validator client, conformance).
#pragma once
#include "perp_spec.hpp"
#include "engine.hpp"
#include <cstring>
namespace enc {
inline void put(uint8_t* p, u64 v, int n) { for (int i = 0; i < n; i++) p[i] = (v >> (8 * i)) & 0xff; }
inline u64 get(const uint8_t* p, int n) { u64 v = 0; for (int i = 0; i < n; i++) v |= (u64)p[i] << (8 * i); return v; }
inline void header(uint8_t* p, uint16_t market, uint8_t nc, uint8_t np) { p[spec::BATCH_HEADER_TAG_OFF] = spec::IX_BATCH; put(p + spec::BATCH_HEADER_MARKET_OFF, market, 2);
  p[spec::BATCH_HEADER_N_CANCEL_OFF] = nc; p[spec::BATCH_HEADER_N_PLACE_OFF] = np; }
inline void cancel(uint8_t* p, u64 id_or_cid, uint8_t side, u64 price) { put(p + spec::CANCEL_ITEM_ORDER_ID_OFF, id_or_cid, 8); p[spec::CANCEL_ITEM_SIDE_OFF] = side; put(p + spec::CANCEL_ITEM_PRICE_OFF, price, 8); }
inline uint8_t flags(const Args& a) { return (uint8_t)((a.post_only ? spec::FLAG_POST_ONLY : 0) | (a.reduce_only ? spec::FLAG_REDUCE_ONLY : 0) | (a.ioc ? spec::FLAG_IOC : 0)
  | (a.fok ? spec::FLAG_FOK : 0) | (a.alo_slide ? spec::FLAG_ALO_SLIDE : 0) | (((u64)a.stp << spec::FLAG_STP_SHIFT) & spec::FLAG_STP_MASK)); }
inline void place(uint8_t* p, const Args& a) {
  p[spec::PLACE_ITEM_SIDE_OFF] = a.bid ? spec::SIDE_BID : spec::SIDE_ASK; p[spec::PLACE_ITEM_FLAGS_OFF] = flags(a); p[spec::PLACE_ITEM_KIND_OFF] = a.kind;
  put(p + spec::PLACE_ITEM_PRICE_OFF, a.price, 8); put(p + spec::PLACE_ITEM_QTY_OFF, a.qty, 8); put(p + spec::PLACE_ITEM_EXPIRY_SLOT_OFF, a.expiry, 8);
  put(p + spec::PLACE_ITEM_ORACLE_BAND_BPS_OFF, a.band, 2); put(p + spec::PLACE_ITEM_CID_OFF, a.cid, 8); put(p + spec::PLACE_ITEM_A1_OFF, (u64)a.a1, 8);
  put(p + spec::PLACE_ITEM_A2_OFF, a.a2, 8); put(p + spec::PLACE_ITEM_A3_OFF, a.a3, 8); }
inline Args decode_place(const uint8_t* p) { u64 f = p[spec::PLACE_ITEM_FLAGS_OFF];
  Args a{p[0] == spec::SIDE_BID, get(p + spec::PLACE_ITEM_PRICE_OFF, 8), get(p + spec::PLACE_ITEM_QTY_OFF, 8), (f & spec::FLAG_POST_ONLY) != 0, (f & spec::FLAG_REDUCE_ONLY) != 0,
    (f & spec::FLAG_IOC) != 0, get(p + spec::PLACE_ITEM_EXPIRY_SLOT_OFF, 8), (uint16_t)get(p + spec::PLACE_ITEM_ORACLE_BAND_BPS_OFF, 2)};
  a.fok = f & spec::FLAG_FOK; a.alo_slide = f & spec::FLAG_ALO_SLIDE; a.stp = (f & spec::FLAG_STP_MASK) >> spec::FLAG_STP_SHIFT; a.kind = p[spec::PLACE_ITEM_KIND_OFF];
  a.cid = get(p + spec::PLACE_ITEM_CID_OFF, 8); a.a1 = (int64_t)get(p + spec::PLACE_ITEM_A1_OFF, 8); a.a2 = get(p + spec::PLACE_ITEM_A2_OFF, 8); a.a3 = get(p + spec::PLACE_ITEM_A3_OFF, 8); return a; }
// MM spline: one ladder per side = one place item (vs N discrete items).
inline Args spline(bool bid, u64 p0, int64_t step, u64 base_qty, u64 levels, u64 qty_step, u64 cid, u64 expiry, uint16_t band) {
  Args a{bid, p0, base_qty, true, false, false, expiry, band}; a.kind = spec::KIND_SPLINE; a.a1 = step; a.a2 = levels; a.a3 = qty_step; a.cid = cid; a.alo_slide = true; return a; }
}
