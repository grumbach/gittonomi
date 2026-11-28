// zlib (RFC 1950) / DEFLATE (RFC 1951) decoder that also reports how many
// input bytes the stream used. Git pack entries do not record their compressed
// length, so the pack reader needs this; DecompressionStream cannot say it.
// A JavaScript translation of puff.c (zlib's contrib/puff, version 2.3) by Mark
// Adler: canonical Huffman decoding, bit by bit. Altered from the original (ported
// to JavaScript, with an input-length report and errors as exceptions). Its notice:
//
//   Copyright (C) 2002-2013 Mark Adler, all rights reserved
//   version 2.3, 21 Jan 2013
//
//   This software is provided 'as-is', without any express or implied
//   warranty.  In no event will the author be held liable for any damages
//   arising from the use of this software.
//
//   Permission is granted to anyone to use this software for any purpose,
//   including commercial applications, and to alter it and redistribute it
//   freely, subject to the following restrictions:
//
//   1. The origin of this software must not be misrepresented; you must not
//      claim that you wrote the original software. If you use this software
//      in a product, an acknowledgment in the product documentation would be
//      appreciated but is not required.
//   2. Altered source versions must be plainly marked as such, and must not be
//      misrepresented as being the original software.
//   3. This notice may not be removed or altered from any source distribution.
//
//   Mark Adler    madler@alumni.caltech.edu

const MAXBITS = 15;
const LBASE = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEXT = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DBASE = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DEXT = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
const ORDER = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

export class InflateError extends Error {}

class Huffman {
  constructor(lengths) {
    this.count = new Uint16Array(MAXBITS + 1);
    this.symbol = new Uint16Array(lengths.length);
    for (const l of lengths) this.count[l] += 1;
    const offs = new Uint16Array(MAXBITS + 1);
    for (let len = 1; len < MAXBITS; len++) offs[len + 1] = offs[len] + this.count[len];
    for (let s = 0; s < lengths.length; s++) if (lengths[s] !== 0) this.symbol[offs[lengths[s]]++] = s;
    // Over-subscribed sets are invalid; incomplete ones are allowed (puff rules).
    let left = 1;
    for (let len = 1; len <= MAXBITS; len++) {
      left <<= 1;
      left -= this.count[len];
      if (left < 0) throw new InflateError('over-subscribed Huffman code');
    }
  }
}

class Reader {
  constructor(buf, pos, out) {
    this.buf = buf;
    this.pos = pos;
    this.bitbuf = 0;
    this.bitcnt = 0;
    this.out = out;
    this.outLen = 0;
  }

  bits(need) {
    let val = this.bitbuf;
    while (this.bitcnt < need) {
      if (this.pos >= this.buf.length) throw new InflateError('input ended inside a deflate stream');
      val |= this.buf[this.pos++] << this.bitcnt;
      this.bitcnt += 8;
    }
    this.bitbuf = val >>> need;
    this.bitcnt -= need;
    return val & ((1 << need) - 1);
  }

  decode(h) {
    let code = 0;
    let first = 0;
    let index = 0;
    for (let len = 1; len <= MAXBITS; len++) {
      code |= this.bits(1);
      const count = h.count[len];
      if (code - count < first) return h.symbol[index + (code - first)];
      index += count;
      first += count;
      first <<= 1;
      code <<= 1;
    }
    throw new InflateError('invalid Huffman code');
  }

  put(byte) {
    if (this.outLen >= this.out.length) this.grow(this.outLen + 1);
    this.out[this.outLen++] = byte;
  }

  grow(min) {
    if (this.fixedSize !== undefined) throw new InflateError('output larger than declared');
    const next = new Uint8Array(Math.max(min, this.out.length * 2, 1024));
    next.set(this.out.subarray(0, this.outLen));
    this.out = next;
  }

  stored() {
    this.bitbuf = 0;
    this.bitcnt = 0;
    if (this.pos + 4 > this.buf.length) throw new InflateError('input ended in a stored block header');
    const len = this.buf[this.pos] | (this.buf[this.pos + 1] << 8);
    const nlen = this.buf[this.pos + 2] | (this.buf[this.pos + 3] << 8);
    this.pos += 4;
    if (len !== (~nlen & 0xffff)) throw new InflateError('stored block length check failed');
    if (this.pos + len > this.buf.length) throw new InflateError('input ended in a stored block');
    if (this.outLen + len > this.out.length) this.grow(this.outLen + len);
    this.out.set(this.buf.subarray(this.pos, this.pos + len), this.outLen);
    this.outLen += len;
    this.pos += len;
  }

  codes(lencode, distcode) {
    for (;;) {
      let symbol = this.decode(lencode);
      if (symbol < 256) {
        this.put(symbol);
      } else if (symbol === 256) {
        return;
      } else {
        symbol -= 257;
        if (symbol >= 29) throw new InflateError('invalid length symbol');
        const len = LBASE[symbol] + this.bits(LEXT[symbol]);
        const dsym = this.decode(distcode);
        if (dsym >= 30) throw new InflateError('invalid distance symbol');
        const dist = DBASE[dsym] + this.bits(DEXT[dsym]);
        if (dist > this.outLen) throw new InflateError('distance too far back');
        if (this.outLen + len > this.out.length) this.grow(this.outLen + len);
        for (let i = 0; i < len; i++) {
          this.out[this.outLen] = this.out[this.outLen - dist];
          this.outLen += 1;
        }
      }
    }
  }

  fixed() {
    if (!FIXED.len) {
      const l = new Uint8Array(288);
      l.fill(8, 0, 144);
      l.fill(9, 144, 256);
      l.fill(7, 256, 280);
      l.fill(8, 280, 288);
      FIXED.len = new Huffman(l);
      FIXED.dist = new Huffman(new Uint8Array(30).fill(5));
    }
    this.codes(FIXED.len, FIXED.dist);
  }

  dynamic() {
    const nlen = this.bits(5) + 257;
    const ndist = this.bits(5) + 1;
    const ncode = this.bits(4) + 4;
    if (nlen > 286 || ndist > 30) throw new InflateError('bad dynamic block counts');
    const lengths = new Uint8Array(19);
    for (let i = 0; i < ncode; i++) lengths[ORDER[i]] = this.bits(3);
    const lencode = new Huffman(lengths);
    const all = new Uint8Array(nlen + ndist);
    let index = 0;
    while (index < nlen + ndist) {
      const symbol = this.decode(lencode);
      if (symbol < 16) {
        all[index++] = symbol;
      } else {
        let len = 0;
        let rep;
        if (symbol === 16) {
          if (index === 0) throw new InflateError('repeat with no previous length');
          len = all[index - 1];
          rep = 3 + this.bits(2);
        } else if (symbol === 17) {
          rep = 3 + this.bits(3);
        } else {
          rep = 11 + this.bits(7);
        }
        if (index + rep > nlen + ndist) throw new InflateError('too many code lengths');
        while (rep--) all[index++] = len;
      }
    }
    if (all[256] === 0) throw new InflateError('no end-of-block code');
    this.codes(new Huffman(all.subarray(0, nlen)), new Huffman(all.subarray(nlen)));
  }
}

const FIXED = {};

function adler32(bytes) {
  let a = 1;
  let b = 0;
  for (let i = 0; i < bytes.length; ) {
    const end = Math.min(i + 3800, bytes.length);
    for (; i < end; i++) {
      a += bytes[i];
      b += a;
    }
    a %= 65521;
    b %= 65521;
  }
  return ((b << 16) | a) >>> 0;
}

/**
 * Inflate one zlib stream starting at `start` in `buf`.
 * `expectedSize` (optional) must match the output length exactly.
 * Returns `{ data, end }`: the output and the offset just after the stream
 * (after its Adler-32 checksum, which is verified).
 */
export function inflateZlib(buf, start = 0, expectedSize) {
  if (start + 2 > buf.length) throw new InflateError('input ended in the zlib header');
  const cmf = buf[start];
  const flg = buf[start + 1];
  if ((cmf & 0x0f) !== 8 || (cmf >> 4) > 7 || ((cmf << 8) | flg) % 31 !== 0) throw new InflateError('not a zlib stream');
  if (flg & 0x20) throw new InflateError('preset dictionaries are not supported');
  const sized = expectedSize !== undefined;
  const r = new Reader(buf, start + 2, new Uint8Array(sized ? expectedSize : 1024));
  if (sized) r.fixedSize = expectedSize;
  let last = 0;
  while (!last) {
    last = r.bits(1);
    const type = r.bits(2);
    if (type === 0) r.stored();
    else if (type === 1) r.fixed();
    else if (type === 2) r.dynamic();
    else throw new InflateError('invalid block type');
  }
  if (sized && r.outLen !== expectedSize) throw new InflateError(`inflated ${r.outLen} bytes, expected ${expectedSize}`);
  // The checksum starts at the next byte boundary.
  const pos = r.pos;
  if (pos + 4 > buf.length) throw new InflateError('input ended before the Adler-32 checksum');
  const want = ((buf[pos] << 24) | (buf[pos + 1] << 16) | (buf[pos + 2] << 8) | buf[pos + 3]) >>> 0;
  const data = r.out.subarray(0, r.outLen);
  if (adler32(data) !== want) throw new InflateError('Adler-32 checksum mismatch');
  return { data, end: pos + 4 };
}
