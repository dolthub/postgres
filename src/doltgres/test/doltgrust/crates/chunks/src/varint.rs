// Copyright 2026 Dolthub, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Variable-length unsigned integers: seven bits per byte, low bits first, with the high bit set on every byte but
//! the last.

use vstd::prelude::*;

use crate::{Error, Result};

verus! {

/// enc is a value's varint: seven bits per byte, low bits first, with the high bit set on every byte but the last.
pub open spec fn enc(v: nat) -> Seq<u8>
    decreases v,
{
    if v < 128 {
        seq![v as u8]
    } else {
        seq![(v % 128 + 128) as u8] + enc(v / 128)
    }
}

/// lemma_low_byte proves that a value's low byte with the high bit set is its low seven bits plus 128.
proof fn lemma_low_byte(v: u64)
    requires
        v >= 0x80,
    ensures
        (v as u8 | 0x80) == ((v % 128) + 128) as u8,
{
    assert((v as u8 | 0x80) == ((v & 0x7f) | 0x80) as u8) by (bit_vector);
    assert(v & 0x7f == v % 128) by (bit_vector);
    assert(((v & 0x7f) | 0x80) == (v & 0x7f) + 0x80) by (bit_vector);
}

/// put_varint appends the value as a varint.
pub fn put_varint(out: &mut Vec<u8>, value: u64)
    ensures
        final(out)@ == old(out)@ + enc(value as nat),
{
    let ghost start = old(out)@;
    let ghost whole = value as nat;
    let mut value = value;
    while value >= 0x80
        invariant
            start + enc(whole) == out@ + enc(value as nat),
        decreases value,
    {
        let ghost before = value;
        proof {
            lemma_low_byte(value);
            assert(value >> 7 == value / 128) by (bit_vector);
        }
        out.push(value as u8 | 0x80);
        value >>= 7;
        proof {
            assert(enc(before as nat) == seq![((before as nat) % 128 + 128) as u8] + enc(
                value as nat,
            ));
            assert(out@ + enc(value as nat) =~= start + enc(whole));
        }
    }
    out.push(value as u8);
    proof {
        assert(out@ =~= start + enc(whole));
    }
}

/// lemma_enc_len proves that a value below a power of 128 takes at most that power's number of bytes as a varint, and
/// one of 128 or more takes at least two.
proof fn lemma_enc_len(v: nat, k: nat)
    requires
        k >= 1,
        v < pow128(k),
    ensures
        enc(v).len() <= k,
        v >= 128 ==> enc(v).len() >= 2,
    decreases k,
{
    if v >= 128 {
        assert(k >= 2) by {
            if k == 1 {
                assert(pow128(1) == 128) by {
                    reveal_with_fuel(pow128, 2);
                }
            }
        };
        assert(v / 128 < pow128((k - 1) as nat)) by (nonlinear_arith)
            requires
                v < pow128(k),
                pow128(k) == 128 * pow128((k - 1) as nat),
        ;
        lemma_enc_len(v / 128, (k - 1) as nat);
    }
}

/// varint_len returns the number of bytes the value takes as a varint.
pub fn varint_len(value: u64) -> (len: usize)
    ensures
        len == enc(value as nat).len(),
{
    proof {
        reveal_with_fuel(pow128, 11);
        lemma_enc_len(value as nat, 10);
    }
    let mut len: usize = 1;
    let mut rest = value;
    while rest >= 0x80
        invariant
            enc(value as nat).len() == len - 1 + enc(rest as nat).len(),
            enc(value as nat).len() <= 10,
            1 <= len <= 10,
            pow128(10) > u64::MAX,
        decreases rest,
    {
        proof {
            lemma_enc_len(rest as nat, 10);
            assert(rest >> 7 == rest / 128) by (bit_vector);
        }
        rest >>= 7;
        len += 1;
    }
    len
}

/// sdec is the value of the varint at the start of bytes from their `i`th byte on and how many bytes it takes through
/// its last, or None for bytes that start with no varint in its shortest form below 2^64.
pub open spec fn sdec(s: Seq<u8>, i: nat) -> Option<(nat, nat)>
    decreases 10 - i,
{
    if i >= 10 || i >= s.len() {
        None
    } else if i == 9 && s[i as int] > 1 {
        None
    } else if s[i as int] < 128 {
        if s[i as int] == 0 && i > 0 {
            None
        } else {
            Some((s[i as int] as nat * pow128(i), i + 1))
        }
    } else {
        match sdec(s, i + 1) {
            Some((v, k)) => Some((((s[i as int] - 128) as nat) * pow128(i) + v, k)),
            None => None,
        }
    }
}

/// lemma_sdec_takes proves that a varint read from the `i`th byte on ends past that byte and within the bytes.
pub proof fn lemma_sdec_takes(s: Seq<u8>, i: nat)
    ensures
        sdec(s, i) matches Some((_, k)) ==> i < k <= s.len(),
    decreases 10 - i,
{
    if i < 10 && i < s.len() && !(i == 9 && s[i as int] > 1) && s[i as int] >= 128 {
        lemma_sdec_takes(s, i + 1);
    }
}

/// lemma_sdec_enc proves that a value's varint, from the `i`th byte on, reads back as the value at that place and ends
/// after its bytes, when the value at that place is below 2^64.
pub proof fn lemma_sdec_enc(s: Seq<u8>, i: nat, w: nat)
    requires
        i < 10,
        i + enc(w).len() <= s.len(),
        s.subrange(i as int, (i + enc(w).len()) as int) == enc(w),
        i == 0 || w > 0,
        w * pow128(i) <= u64::MAX,
    ensures
        sdec(s, i) == Some((w * pow128(i), i + enc(w).len())),
    decreases w,
{
    reveal_with_fuel(pow128, 11);
    let p = pow128(i);
    assert(s[i as int] == enc(w)[0]);
    if w < 128 {
        if i == 9 {
            assert(w <= 1) by (nonlinear_arith)
                requires
                    w * pow128(9) <= u64::MAX,
                    pow128(9) == 0x8000_0000_0000_0000,
            ;
        }
    } else {
        let r = w / 128;
        assert(enc(w) == seq![(w % 128 + 128) as u8] + enc(r));
        assert(i < 9) by {
            if i == 9 {
                assert(w * pow128(9) > u64::MAX) by (nonlinear_arith)
                    requires
                        w >= 128,
                        pow128(9) == 0x8000_0000_0000_0000,
                ;
            }
        };
        assert(s.subrange((i + 1) as int, (i + 1 + enc(r).len()) as int) =~= enc(r)) by {
            assert forall|j: int| 0 <= j < enc(r).len() implies s[i + 1 + j] == enc(r)[j] by {
                assert(s.subrange(i as int, (i + enc(w).len()) as int)[1 + j] == enc(w)[1 + j]);
            };
        };
        assert(pow128(i + 1) == 128 * p);
        assert(r * pow128(i + 1) <= w * p) by (nonlinear_arith)
            requires
                pow128(i + 1) == 128 * p,
                r == w / 128,
        ;
        assert(r > 0);
        lemma_sdec_enc(s, i + 1, r);
        assert(((w % 128) as nat) * p + r * pow128(i + 1) == w * p) by (nonlinear_arith)
            requires
                pow128(i + 1) == 128 * p,
                r == w / 128,
                w == 128 * (w / 128) + w % 128,
        ;
    }
}

/// lemma_enc_sdec proves that the bytes a varint read from the `i`th byte on takes are the varint of its value at
/// that place, a value no part of which lies below that place.
pub proof fn lemma_enc_sdec(s: Seq<u8>, i: nat)
    requires
        sdec(s, i) is Some,
    ensures
        ({
            let (v, k) = sdec(s, i)->0;
            &&& pow128(i) > 0
            &&& v % pow128(i) == 0
            &&& (i == 0 || v > 0)
            &&& s.subrange(i as int, k as int) == enc(v / pow128(i))
        }),
    decreases 10 - i,
{
    reveal_with_fuel(pow128, 2);
    lemma_pow128_positive(i);
    let p = pow128(i);
    let (v, k) = sdec(s, i)->0;
    let b = s[i as int];
    if b < 128 {
        vstd::arithmetic::div_mod::lemma_div_multiples_vanish(b as int, p as int);
        vstd::arithmetic::div_mod::lemma_mod_multiples_basic(b as int, p as int);
        assert(v == (b as nat) * p);
        assert(v == p * b) by (nonlinear_arith)
            requires
                v == (b as nat) * p,
        ;
        assert(s.subrange(i as int, k as int) =~= enc(v / p));
        assert(i == 0 || b > 0);
        assert(i == 0 || v > 0) by (nonlinear_arith)
            requires
                v == (b as nat) * p,
                p > 0,
                i == 0 || b > 0,
        ;
    } else {
        lemma_enc_sdec(s, i + 1);
        lemma_sdec_takes(s, i + 1);
        let (u, _) = sdec(s, i + 1)->0;
        let q = u / pow128(i + 1);
        assert(pow128(i + 1) == 128 * p);
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(u as int, pow128(i + 1) as int);
        assert(u == pow128(i + 1) * q);
        assert(q > 0);
        let w = (b - 128) as nat + 128 * q;
        assert(v == p * w) by (nonlinear_arith)
            requires
                v == ((b - 128) as nat) * p + u,
                u == 128 * p * q,
                w == (b - 128) as nat + 128 * q,
        ;
        vstd::arithmetic::div_mod::lemma_div_multiples_vanish(w as int, p as int);
        vstd::arithmetic::div_mod::lemma_mod_multiples_basic(w as int, p as int);
        assert(v / p == w);
        assert(w / 128 == q && w % 128 == (b - 128) as nat);
        assert(enc(w) == seq![(w % 128 + 128) as u8] + enc(q));
        assert(s.subrange(i as int, k as int) =~= seq![b] + s.subrange((i + 1) as int, k as int));
        assert(v > 0) by (nonlinear_arith)
            requires
                v == p * w,
                p > 0,
                w >= 128,
        ;
    }
}

/// lemma_pow128_positive proves that 128 to a power is positive.
proof fn lemma_pow128_positive(i: nat)
    ensures
        pow128(i) > 0,
    decreases i,
{
    if i > 0 {
        lemma_pow128_positive((i - 1) as nat);
    }
}

/// pow128 is 128 to a power.
pub open spec fn pow128(i: nat) -> nat
    decreases i,
{
    if i == 0 {
        1
    } else {
        128 * pow128((i - 1) as nat)
    }
}

/// Malformed is why bytes hold no varint where one is read.
pub enum Malformed {
    PastEnd,
    TooLarge,
    NotShortest,
}

/// decode is `read_varint`, failing with why the bytes are malformed.
#[inline]
pub fn decode(bytes: &[u8], at: &mut usize) -> (read: core::result::Result<u64, Malformed>)
    ensures
        *old(at) <= bytes@.len() ==> match sdec(
            bytes@.subrange(*old(at) as int, bytes@.len() as int),
            0,
        ) {
            Some((v, k)) => read == Ok::<u64, Malformed>(v as u64) && v <= u64::MAX && *final(at)
                == *old(at) + k,
            None => read is Err,
        },
        *old(at) > bytes@.len() ==> read == Err::<u64, Malformed>(Malformed::PastEnd),
        *old(at) <= bytes@.len() ==> *old(at) <= *final(at) <= bytes@.len(),
{
    proof {
        reveal_with_fuel(sdec, 2);
    }
    if *at < bytes.len() && bytes[*at] < 0x80 {
        let byte = bytes[*at];
        proof {
            let s = bytes@.subrange(*at as int, bytes@.len() as int);
            assert(s.len() >= 1);
            assert(s[0] == byte);
            assert(pow128(0) == 1);
            assert(sdec(s, 0) == Some(((byte as nat), 1nat)));
        }
        *at += 1;
        return Ok(byte as u64);
    }
    decode_long(bytes, at)
}

/// decode_long is `read_varint` for a varint that takes more than one byte or runs past the data, failing with why
/// it is malformed.
fn decode_long(bytes: &[u8], at: &mut usize) -> (read: core::result::Result<u64, Malformed>)
    ensures
        *old(at) <= bytes@.len() ==> match sdec(
            bytes@.subrange(*old(at) as int, bytes@.len() as int),
            0,
        ) {
            Some((v, k)) => read == Ok::<u64, Malformed>(v as u64) && v <= u64::MAX && *final(at)
                == *old(at) + k,
            None => read is Err,
        },
        *old(at) > bytes@.len() ==> read == Err::<u64, Malformed>(Malformed::PastEnd),
        *old(at) <= bytes@.len() ==> *old(at) <= *final(at) <= bytes@.len(),
{
    let ghost start = *at as int;
    let ghost s = bytes@.subrange(start, bytes@.len() as int);
    let mut value = 0u64;
    let mut shift: u32 = 0;
    let mut i: usize = 0;
    proof {
        vstd::arithmetic::power2::lemma2_to64();
    }
    while i < 10
        invariant
            i <= 10,
            0 <= start,
            start == *old(at),
            start > bytes@.len() ==> i == 0,
            shift == 7 * i,
            *at == start + i,
            start + i <= bytes@.len() || i == 0,
            start <= bytes@.len() ==> s == bytes@.subrange(start, bytes@.len() as int),
            (value as nat) < pow128(i as nat),
            pow128(i as nat) == vstd::arithmetic::power2::pow2(shift as nat),
            start <= bytes@.len() && i <= s.len() ==> sdec(s, 0) == match sdec(s, i as nat) {
                Some((v, k)) => Some((value as nat + v, k)),
                None => None::<(nat, nat)>,
            },
        decreases 10 - i,
    {
        proof {
            reveal_with_fuel(sdec, 2);
        }
        proof {
            if start <= bytes@.len() {
                assert(s.len() == bytes@.len() - start);
            }
        }
        if *at >= bytes.len() {
            proof {
                if start <= bytes@.len() {
                    assert(i == s.len());
                    assert(sdec(s, i as nat) is None);
                }
            }
            return Err(Malformed::PastEnd);
        }
        let byte = bytes[*at];
        proof {
            assert(s[i as int] == bytes@[start + i]);
        }
        *at += 1;
        if shift == 63 && byte > 1 {
            return Err(Malformed::TooLarge);
        }
        let low = (byte & 0x7f) as u64;
        proof {
            assert(low == byte % 128) by (bit_vector)
                requires
                    low == (byte & 0x7f) as u64,
            ;
            lemma_shift_adds(value, low, shift, i as nat, byte);
        }
        let ghost before = value;
        value |= low << shift;
        if byte & 0x80 == 0 {
            proof {
                assert(byte < 128) by (bit_vector)
                    requires
                        byte & 0x80 == 0,
                ;
            }
            if byte == 0 && shift > 0 {
                return Err(Malformed::NotShortest);
            }
            proof {
                assert(low == byte);
                assert(sdec(s, i as nat) == Some(
                    ((byte as nat) * pow128(i as nat), (i + 1) as nat),
                ));
                assert(value as nat == before as nat + (byte as nat) * pow128(i as nat));
            }
            return Ok(value);
        }
        proof {
            assert(byte >= 128) by (bit_vector)
                requires
                    byte & 0x80 != 0,
            ;
        }
        shift += 7;
        i += 1;
        proof {
            lemma_pow128_step(i as nat, shift);
        }
    }
    Err(Malformed::TooLarge)
}

/// lemma_pow128_step proves that 128 to a power is the matching power of two, one step on.
proof fn lemma_pow128_step(i: nat, shift: u32)
    requires
        i >= 1,
        shift == 7 * i,
        pow128((i - 1) as nat) == vstd::arithmetic::power2::pow2((shift - 7) as nat),
    ensures
        pow128(i) == vstd::arithmetic::power2::pow2(shift as nat),
{
    vstd::arithmetic::power2::lemma_pow2_adds(7, (shift - 7) as nat);
    vstd::arithmetic::power2::lemma2_to64();
}

/// lemma_shift_adds proves that or-ing a byte's low seven bits, shifted into place, onto the bits read before them
/// adds them, below the next power of 128.
proof fn lemma_shift_adds(value: u64, low: u64, shift: u32, i: nat, byte: u8)
    requires
        shift == 7 * i,
        i < 10,
        low < 128,
        shift == 63 ==> low <= 1,
        (value as nat) < pow128(i),
        pow128(i) == vstd::arithmetic::power2::pow2(shift as nat),
    ensures
        (value | (low << shift)) as nat == value as nat + low as nat * pow128(i),
        ((value | (low << shift)) as nat) < pow128(i) * 128,
{
    let p = vstd::arithmetic::power2::pow2(shift as nat);
    let sh = shift as u64;
    vstd::arithmetic::power2::lemma2_to64();
    vstd::arithmetic::power2::lemma2_to64_rest();
    assert(vstd::arithmetic::power2::pow2(56) == 0x0100000000000000nat
        && vstd::arithmetic::power2::pow2(63) == 0x8000000000000000nat);
    if shift == 63 {
        assert(p == vstd::arithmetic::power2::pow2(63));
        assert(low * p <= u64::MAX) by (nonlinear_arith)
            requires
                low <= 1,
                p == 0x8000000000000000nat,
        ;
    } else {
        assert(shift <= 56);
        if shift < 56 {
            vstd::arithmetic::power2::lemma_pow2_strictly_increases(shift as nat, 56);
        }
        assert(p <= vstd::arithmetic::power2::pow2(56));
        assert(low * p <= u64::MAX) by (nonlinear_arith)
            requires
                low < 128,
                p <= 0x0100000000000000nat,
        ;
    }
    assert(1 * p <= u64::MAX);
    vstd::bits::lemma_u64_shl_is_mul(low, sh);
    vstd::bits::lemma_u64_shl_is_mul(1, sh);
    assert(value < (1u64 << sh));
    assert((value | (low << sh)) == value + (low << sh)) by (bit_vector)
        requires
            value < (1u64 << sh),
            sh < 64,
    ;
    assert(value as nat + low as nat * p < p * 128) by (nonlinear_arith)
        requires
            (value as nat) < p,
            low < 128,
    ;
}

} // verus!

/// read_varint reads a varint at the position and moves the position past it. A varint must be written in its
/// shortest form, so that every value has exactly one encoding.
#[inline]
pub fn read_varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    decode(bytes, at).map_err(Malformed::error)
}

impl Malformed {
    /// error returns the error of bytes malformed so.
    pub(crate) fn error(self) -> Error {
        Error::corrupt(match self {
            Malformed::PastEnd => "varint runs past the end of its data",
            Malformed::TooLarge => "varint is too large",
            Malformed::NotShortest => "varint is not in its shortest form",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for value in [0, 1, 127, 128, 255, 16383, 16384, u32::MAX as u64, u64::MAX - 1, u64::MAX] {
            let mut out = Vec::new();
            put_varint(&mut out, value);
            assert_eq!(out.len(), varint_len(value));
            let mut at = 0;
            assert_eq!(read_varint(&out, &mut at).unwrap(), value);
            assert_eq!(at, out.len());
        }
    }

    #[test]
    fn rejects_long_forms() {
        assert!(read_varint(&[0x80, 0x00], &mut 0).is_err());
        assert!(read_varint(&[0x80], &mut 0).is_err());
        assert!(read_varint(&[0xff; 10], &mut 0).is_err());
    }
}
