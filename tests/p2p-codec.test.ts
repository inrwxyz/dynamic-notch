import { describe, expect, it } from 'vitest';
import {
  decode,
  encode,
  nowMinutes,
  parseSdp,
  randomCode,
  toSdp,
} from '../src/js/features/file-transfer/p2p-codec.js';

const SAMPLE_SDP = [
  'v=0',
  'o=- 4611731400430051336 2 IN IP4 127.0.0.1',
  's=-',
  't=0 0',
  'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
  'c=IN IP4 0.0.0.0',
  'a=ice-ufrag:AbCd',
  'a=ice-pwd:AbCdEfGhIjKlMnOpQrStUvWx',
  'a=fingerprint:sha-256 01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF',
  'a=setup:actpass',
  'a=candidate:1 1 udp 1677729535 203.0.113.42 54321 typ srflx raddr 0.0.0.0 rport 0 generation 0',
  'a=candidate:2 1 udp 2122260223 192.168.1.25 51000 typ host generation 0',
  'a=candidate:3 1 udp 2122260223 127.0.0.1 9999 typ host generation 0',
].join('\r\n');

describe('P2P compact handshake codec', () => {
  it('encodes offers and answers into compact single-token Base62 IX codes without punctuation', () => {
    const info = parseSdp(SAMPLE_SDP);
    expect(info.cands).toHaveLength(2);
    expect(info.cands[0].ip).toEqual([203, 0, 113, 42]);
    expect(info.cands[1].ip).toEqual([192, 168, 1, 25]);

    const sid = randomCode();
    expect(sid).toMatch(/^[0-9A-F]{6}$/);

    const offer = encode({ type: 'offer', code: sid, minutes: nowMinutes(), info });
    expect(offer.startsWith('IX')).toBe(true);
    expect(offer).toMatch(/^IX[0-9A-Za-z]+$/);
    expect(offer.length).toBeLessThanOrEqual(104);

    const decoded = decode(offer);
    expect(decoded.type).toBe('offer');
    expect(decoded.code).toBe(sid);
    expect(decoded.minutes).not.toBeNull();
    expect(Math.abs((decoded.minutes as number) - nowMinutes())).toBeLessThanOrEqual(1);
    expect(decoded.info.ufrag).toBe('AbCd');
    expect(decoded.info.pwd).toBe('AbCdEfGhIjKlMnOpQrStUvWx');
    expect(decoded.info.cands).toEqual(info.cands);

    const sdpOut = toSdp(decoded.info, 'offer');
    expect(sdpOut).toContain('a=ice-ufrag:AbCd');
    expect(sdpOut).toContain('203.0.113.42 54321');
    expect(sdpOut).toContain('192.168.1.25 51000');

    const answer = encode({ type: 'answer', code: sid, info: { ...info, passive: true } });
    expect(answer.length).toBeLessThan(offer.length);
    const decAnswer = decode(`  ${answer}\n`);
    expect(decAnswer.type).toBe('answer');
    expect(decAnswer.code).toBe(sid);
    expect(decAnswer.info.passive).toBe(true);
  });

  it('rejects tampered or invalid codes', () => {
    const info = parseSdp(SAMPLE_SDP);
    const code = encode({ type: 'offer', code: randomCode(), minutes: nowMinutes(), info });
    const last = code.slice(-1) === 'Z' ? 'Y' : 'Z';
    const tampered = code.slice(0, -1) + last;

    expect(() => decode(tampered)).toThrow();
    expect(() => decode('IXinvalid')).toThrow();
    expect(() => decode('')).toThrow();
  });

  it('keeps backward decode support for legacy ISL- Base32 codes', () => {
    // Reconstruct a minimal valid v3 Base32 body + CRC16
    const ALPHA = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
    const b32enc = (bytes: number[]): string => {
      let out = '', buf = 0, bits = 0;
      for (const b of bytes) {
        buf = (buf << 8) | b;
        bits += 8;
        while (bits >= 5) {
          out += ALPHA[(buf >> (bits - 5)) & 31];
          bits -= 5;
        }
        buf &= (1 << bits) - 1;
      }
      if (bits > 0) out += ALPHA[(buf << (5 - bits)) & 31];
      return out;
    };
    const crc16 = (bytes: number[]): number => {
      let c = 0xffff;
      for (const b of bytes) {
        c ^= b << 8;
        for (let i = 0; i < 8; i++) c = (c & 0x8000) ? ((c << 1) ^ 0x1021) & 0xffff : (c << 1) & 0xffff;
      }
      return c;
    };

    const body: number[] = [
      (3 << 6) | (1 << 5) | (1 << 1) | 1, // v3, answer, compact=0, 1 cand, host=1
      1, 2, 3, 4, 5,
      4, 65, 66, 67, 68, // ufrag "ABCD"
      4, 80, 81, 82, 83, // pwd "PQRS"
      ...Array.from({ length: 32 }, (_, i) => i),
      192, 168, 1, 10, 0x1f, 0x90, // 192.168.1.10:8080
    ];
    const crc = crc16(body);
    body.push((crc >> 8) & 255, crc & 255);
    const legacy = 'ISL-' + b32enc(body).replace(/(.{6})(?=.)/g, '$1-');

    const decoded = decode(legacy);
    expect(decoded.type).toBe('answer');
    expect(decoded.info.ufrag).toBe('ABCD');
    expect(decoded.info.cands).toEqual([{ ip: [192, 168, 1, 10], port: 8080 }]);
  });

  it('decodes transitional DN-prefixed Base62 codes seamlessly', () => {
    const info = parseSdp(SAMPLE_SDP);
    const ixCode = encode({ type: 'offer', code: randomCode(), minutes: nowMinutes(), info });
    const dnCode = 'DN' + ixCode.slice(2);
    const decoded = decode(dnCode);
    expect(decoded.type).toBe('offer');
    expect(decoded.info.ufrag).toBe('AbCd');
  });
});
