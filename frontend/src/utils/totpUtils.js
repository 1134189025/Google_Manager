import { generateSync, createGuardrails } from 'otplib';

export const TOTP_GUARDRAILS = createGuardrails({ MIN_SECRET_BYTES: 8 });

const BASE32_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';

/**
 * 从 `otpauth://...&secret=XXXX` 提取 `secret` 参数（大小写不敏感）；
 * 非 `otpauth://` 原样 trim 返回（与 Rust `src-tauri/src/totp.rs::extract_secret` 对齐）。
 */
export function extractTotpSecret(raw) {
    const trimmed = String(raw ?? '').trim();
    if (trimmed.length >= 10 && trimmed.slice(0, 10).toLowerCase() === 'otpauth://') {
        try {
            const parsed = new URL(trimmed);
            for (const [k, v] of parsed.searchParams.entries()) {
                if (k.toLowerCase() === 'secret') {
                    const s = v.trim();
                    if (s) return s;
                }
            }
        } catch {
            // 兜底：若 URL 中含非法字符导致 URL 解析失败，直接从 query 中解析 secret 参数
        }
        const qIdx = trimmed.indexOf('?');
        if (qIdx >= 0) {
            const queryWithHash = trimmed.slice(qIdx + 1);
            const hashIdx = queryWithHash.indexOf('#');
            const query = hashIdx >= 0 ? queryWithHash.slice(0, hashIdx) : queryWithHash;
            for (const pair of query.split('&')) {
                const eqIdx = pair.indexOf('=');
                if (eqIdx < 0) continue;
                const k = pair.slice(0, eqIdx).trim();
                const v = pair.slice(eqIdx + 1);
                if (k.toLowerCase() === 'secret') {
                    let decoded = v;
                    try {
                        decoded = decodeURIComponent(v.replace(/\+/g, ' '));
                    } catch {
                        // 保留原文
                    }
                    const s = decoded.trim();
                    if (s) return s;
                }
            }
        }
    }
    return trimmed;
}

/**
 * 宽松 RFC 4648 Base32 解码（与 Rust `src-tauri/src/totp.rs::decode_base32_permissive` 完全同算法，
 * 过滤空白、`-`、`=` 后转大写，兼容无填充及 34 位末位非零的 Google 2FA 密钥）。
 * 长度不足 8 字节或包含非法字符时返回 null。
 */
export function decodeBase32Permissive(raw) {
    const str = String(raw ?? '');
    const out = [];
    let buffer = 0;
    let bits = 0;
    let sawAny = false;

    for (let i = 0; i < str.length; i += 1) {
        const ch = str[i];
        if (ch === '-' || ch === '=' || /\s/.test(ch)) {
            continue;
        }
        const upper = ch.toUpperCase();
        const code = upper.charCodeAt(0);
        let val;
        if (code >= 65 && code <= 90) {
            // 'A'..'Z' -> 0..25
            val = code - 65;
        } else if (code >= 50 && code <= 55) {
            // '2'..'7' -> 26..31
            val = code - 50 + 26;
        } else {
            return null;
        }
        sawAny = true;
        buffer = ((buffer << 5) | val) & 0xffffffff;
        bits += 5;
        if (bits >= 8) {
            bits -= 8;
            out.push((buffer >>> bits) & 0xff);
        }
    }

    if (!sawAny || out.length < 8) {
        return null;
    }
    return new Uint8Array(out);
}

/**
 * 将字节数组严格按 RFC 4648 编码回无非零尾位的标准 Base32 字符串
 * （用于兼容 otplib@13 的严格 Base32 校验）。
 */
export function encodeBase32Standard(bytes) {
    if (!bytes || bytes.length === 0) return '';
    let out = '';
    let buffer = 0;
    let bits = 0;

    for (let i = 0; i < bytes.length; i += 1) {
        buffer = (buffer << 8) | (bytes[i] & 0xff);
        bits += 8;
        while (bits >= 5) {
            bits -= 5;
            out += BASE32_ALPHABET[(buffer >>> bits) & 0x1f];
        }
    }

    if (bits > 0) {
        out += BASE32_ALPHABET[(buffer << (5 - bits)) & 0x1f];
    }

    return out;
}

/**
 * 本地计算 6 位 TOTP 验证码（支持标准 Base32、`otpauth://` URI 与 34 位末位非零 Google 2FA 密钥）。
 */
export function computeLocalTotp(secret, nowEpochSec) {
    const extracted = extractTotpSecret(secret);
    if (!extracted) return null;
    const bytes = decodeBase32Permissive(extracted);
    if (!bytes) return null;
    const canonicalBase32 = encodeBase32Standard(bytes);
    if (!canonicalBase32) return null;

    const now = typeof nowEpochSec === 'number' && Number.isFinite(nowEpochSec)
        ? Math.floor(nowEpochSec)
        : Math.floor(Date.now() / 1000);

    try {
        const code = generateSync({
            secret: canonicalBase32,
            epoch: now,
            guardrails: TOTP_GUARDRAILS,
        });
        const period = 30;
        const expiry = period - (((now % period) + period) % period);
        return {
            secret,
            code,
            expiry,
            period,
        };
    } catch {
        return null;
    }
}
