"""Pure-Python ISO/IEC 18004 QR Code generator (Byte mode, Versions 1..8, ECC M/L).

Zero external dependencies so DeskDive's CardputerZero GUI can render crisp,
phone-scannable QR codes directly on the 320x170 ST7789V LCD.
"""
from __future__ import annotations

# Capacity in bytes for Byte mode (Versions 1..8)
_CAP_M = [0, 14, 26, 42, 62, 84, 106, 122, 152]
_CAP_L = [0, 17, 32, 53, 78, 106, 134, 154, 192]

# (total_codewords, ec_codewords_per_block, blocks_group1, data_cw_group1, blocks_group2, data_cw_group2)
_BLOCKS_M = {
    1: (26, 10, 1, 16, 0, 0),
    2: (44, 16, 1, 28, 0, 0),
    3: (70, 26, 1, 44, 0, 0),
    4: (100, 18, 2, 32, 0, 0),
    5: (134, 24, 2, 43, 0, 0),
    6: (172, 16, 4, 27, 0, 0),
    7: (196, 18, 4, 31, 0, 0),
    8: (242, 22, 2, 38, 2, 39),
}
_BLOCKS_L = {
    1: (26, 7, 1, 19, 0, 0),
    2: (44, 10, 1, 34, 0, 0),
    3: (70, 15, 1, 55, 0, 0),
    4: (100, 20, 1, 80, 0, 0),
    5: (134, 26, 1, 108, 0, 0),
    6: (172, 18, 2, 68, 0, 0),
    7: (196, 20, 2, 78, 0, 0),
    8: (242, 24, 2, 97, 0, 0),
}

_ALIGN_POS = {
    1: [],
    2: [6, 18],
    3: [6, 22],
    4: [6, 26],
    5: [6, 30],
    6: [6, 34],
    7: [6, 22, 38],
    8: [6, 24, 42],
}

# Precomputed 18-bit version info for versions 7..8
_VERSION_INFO = {
    7: 0x07C94,
    8: 0x085BC,
}

# GF(256) with primitive polynomial 0x11D
_GF_EXP = [0] * 512
_GF_LOG = [0] * 256
_x = 1
for _i in range(255):
    _GF_EXP[_i] = _x
    _GF_LOG[_x] = _i
    _x <<= 1
    if _x & 0x100:
        _x ^= 0x11D
for _i in range(255, 512):
    _GF_EXP[_i] = _GF_EXP[_i - 255]


def _gf_mul(a: int, b: int) -> int:
    if a == 0 or b == 0:
        return 0
    return _GF_EXP[_GF_LOG[a] + _GF_LOG[b]]


def _rs_generator(degree: int) -> list[int]:
    poly = [1]
    for i in range(degree):
        factor = [1, _GF_EXP[i]]
        nxt = [0] * (len(poly) + 1)
        for j, a in enumerate(poly):
            for k, b in enumerate(factor):
                nxt[j + k] ^= _gf_mul(a, b)
        poly = nxt
    return poly


def _rs_remainder(data: list[int], ec_len: int) -> list[int]:
    gen = _rs_generator(ec_len)
    rem = list(data) + [0] * ec_len
    for i in range(len(data)):
        coef = rem[i]
        if coef != 0:
            for j in range(1, len(gen)):
                rem[i + j] ^= _gf_mul(gen[j], coef)
    return rem[len(data) :]


def _format_bits(ecc_indicator: int, mask: int) -> int:
    data = (ecc_indicator << 3) | mask
    rem = data << 10
    for i in range(14, 9, -1):
        if rem & (1 << i):
            rem ^= 0x537 << (i - 10)
    return ((data << 10) | rem) ^ 0x5412


def _choose_version(data_len: int, ecc: str) -> tuple[int, str]:
    caps = _CAP_M if ecc == "M" else _CAP_L
    for v in range(1, 9):
        if data_len <= caps[v]:
            return v, ecc
    if ecc == "M":
        for v in range(1, 9):
            if data_len <= _CAP_L[v]:
                return v, "L"
    raise ValueError(f"QR payload too long ({data_len} bytes)")


def _encode_codewords(payload: bytes, version: int, ecc: str) -> list[int]:
    tbl = _BLOCKS_M if ecc == "M" else _BLOCKS_L
    _, ec_len, b1, d1, b2, d2 = tbl[version]
    total_data = b1 * d1 + b2 * d2

    bits: list[int] = []

    def push(val: int, count: int) -> None:
        for shift in range(count - 1, -1, -1):
            bits.append((val >> shift) & 1)

    # Byte mode indicator = 0100, char count = 8 bits for versions 1..9
    push(0b0100, 4)
    push(len(payload), 8)
    for b in payload:
        push(b, 8)

    max_bits = total_data * 8
    term = min(4, max_bits - len(bits))
    push(0, term)
    while len(bits) % 8 != 0:
        bits.append(0)

    data_cw: list[int] = []
    for i in range(0, len(bits), 8):
        byte = 0
        for b in bits[i : i + 8]:
            byte = (byte << 1) | b
        data_cw.append(byte)

    pad_bytes = (0xEC, 0x11)
    pi = 0
    while len(data_cw) < total_data:
        data_cw.append(pad_bytes[pi % 2])
        pi += 1

    blocks_data: list[list[int]] = []
    blocks_ec: list[list[int]] = []
    offset = 0
    for count, size in ((b1, d1), (b2, d2)):
        for _ in range(count):
            blk = data_cw[offset : offset + size]
            offset += size
            blocks_data.append(blk)
            blocks_ec.append(_rs_remainder(blk, ec_len))

    out: list[int] = []
    max_d = max(len(b) for b in blocks_data)
    for i in range(max_d):
        for blk in blocks_data:
            if i < len(blk):
                out.append(blk[i])
    for i in range(ec_len):
        for ec in blocks_ec:
            out.append(ec[i])
    return out


def _mask_bit(mask: int, r: int, c: int) -> bool:
    if mask == 0:
        return (r + c) % 2 == 0
    if mask == 1:
        return r % 2 == 0
    if mask == 2:
        return c % 3 == 0
    if mask == 3:
        return (r + c) % 3 == 0
    if mask == 4:
        return ((r // 2) + (c // 3)) % 2 == 0
    if mask == 5:
        return ((r * c) % 2) + ((r * c) % 3) == 0
    if mask == 6:
        return (((r * c) % 2) + ((r * c) % 3)) % 2 == 0
    return (((r + c) % 2) + ((r * c) % 3)) % 2 == 0


def _penalty(mat: list[list[bool]]) -> int:
    n = len(mat)
    score = 0
    # Rule 1: runs of 5+ same color
    for r in range(n):
        run_c = mat[r][0]
        run_l = 1
        for c in range(1, n):
            if mat[r][c] == run_c:
                run_l += 1
            else:
                if run_l >= 5:
                    score += 3 + (run_l - 5)
                run_c = mat[r][c]
                run_l = 1
        if run_l >= 5:
            score += 3 + (run_l - 5)
    for c in range(n):
        run_c = mat[0][c]
        run_l = 1
        for r in range(1, n):
            if mat[r][c] == run_c:
                run_l += 1
            else:
                if run_l >= 5:
                    score += 3 + (run_l - 5)
                run_c = mat[r][c]
                run_l = 1
        if run_l >= 5:
            score += 3 + (run_l - 5)
    # Rule 2: 2x2 blocks
    for r in range(n - 1):
        for c in range(n - 1):
            v = mat[r][c]
            if v == mat[r][c + 1] == mat[r + 1][c] == mat[r + 1][c + 1]:
                score += 3
    # Rule 3: finder-like patterns
    pat1 = [True, False, True, True, True, False, True, False, False, False, False]
    pat2 = [False, False, False, False, True, False, True, True, True, False, True]
    for r in range(n):
        row = mat[r]
        for c in range(n - 10):
            seg = row[c : c + 11]
            if seg == pat1 or seg == pat2:
                score += 40
    for c in range(n):
        col = [mat[r][c] for r in range(n)]
        for r in range(n - 10):
            seg = col[r : r + 11]
            if seg == pat1 or seg == pat2:
                score += 40
    # Rule 4: dark ratio balance
    dark = sum(1 for row in mat for v in row if v)
    pct = (dark * 100) // (n * n)
    prev5 = abs((pct // 5) * 5 - 50) // 5
    next5 = abs(((pct // 5) * 5 + 5) - 50) // 5
    score += min(prev5, next5) * 10
    return score


def _build_base(version: int) -> tuple[list[list[bool]], list[list[bool]]]:
    n = 17 + 4 * version
    mat = [[False] * n for _ in range(n)]
    func = [[False] * n for _ in range(n)]

    def set_func(r: int, c: int, val: bool) -> None:
        if 0 <= r < n and 0 <= c < n:
            mat[r][c] = val
            func[r][c] = True

    def finder(top: int, left: int) -> None:
        for dr in range(-1, 8):
            for dc in range(-1, 8):
                r, c = top + dr, left + dc
                if not (0 <= r < n and 0 <= c < n):
                    continue
                if dr in (-1, 7) or dc in (-1, 7):
                    set_func(r, c, False)
                elif dr in (0, 6) or dc in (0, 6) or (2 <= dr <= 4 and 2 <= dc <= 4):
                    set_func(r, c, True)
                else:
                    set_func(r, c, False)

    finder(0, 0)
    finder(0, n - 7)
    finder(n - 7, 0)

    # Timing patterns
    for i in range(8, n - 8):
        set_func(6, i, i % 2 == 0)
        set_func(i, 6, i % 2 == 0)

    # Alignment patterns
    pos = _ALIGN_POS[version]
    for r in pos:
        for c in pos:
            if (r == 6 and c == 6) or (r == 6 and c == n - 7) or (r == n - 7 and c == 6):
                continue
            for dr in range(-2, 3):
                for dc in range(-2, 3):
                    val = max(abs(dr), abs(dc)) in (0, 2)
                    set_func(r + dr, c + dc, val)

    # Reserve format areas + dark module
    for i in range(9):
        if i != 6:
            set_func(8, i, False)
            set_func(i, 8, False)
    for i in range(8):
        set_func(8, n - 1 - i, False)
        set_func(n - 1 - i, 8, False)
    set_func(n - 8, 8, True)

    # Version information (versions >= 7)
    if version >= 7:
        vbits = _VERSION_INFO[version]
        for i in range(18):
            bit = bool((vbits >> i) & 1)
            r = i // 3
            c = n - 11 + (i % 3)
            set_func(r, c, bit)
            set_func(c, r, bit)

    return mat, func


def _place_format(mat: list[list[bool]], ecc: str, mask: int) -> None:
    n = len(mat)
    # ISO 18004 ECC indicators: L=01, M=00
    ecc_ind = 0b00 if ecc == "M" else 0b01
    bits = _format_bits(ecc_ind, mask)
    for i in range(15):
        v = bool((bits >> i) & 1)
        # First copy around top-left
        if i < 6:
            mat[i][8] = v
        elif i < 8:
            mat[i + 1][8] = v
        elif i == 8:
            mat[8][7] = v
        else:
            mat[8][14 - i] = v
        # Second copy split bottom-left & top-right
        if i < 8:
            mat[8][n - 1 - i] = v
        else:
            mat[n - 15 + i][8] = v


def encode_qr(text: str, ecc: str = "M") -> list[list[bool]]:
    """Return an N x N boolean matrix (True = dark module) for `text`."""
    payload = text.encode("utf-8")
    version, actual_ecc = _choose_version(len(payload), ecc)
    codewords = _encode_codewords(payload, version, actual_ecc)
    base, func = _build_base(version)
    n = len(base)

    # Place data bits in upward/downward 2-column zigzag
    bit_idx = 0
    total_bits = len(codewords) * 8
    col = n - 1
    upward = True
    while col > 0:
        if col == 6:
            col -= 1
        rows = range(n - 1, -1, -1) if upward else range(n)
        for r in rows:
            for dc in (0, -1):
                c = col + dc
                if not func[r][c]:
                    if bit_idx < total_bits:
                        bit = bool((codewords[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1)
                    else:
                        bit = False
                    base[r][c] = bit
                    bit_idx += 1
        col -= 2
        upward = not upward

    best_mat: list[list[bool]] | None = None
    best_score = 10**9
    for mask in range(8):
        cand = [row[:] for row in base]
        for r in range(n):
            for c in range(n):
                if not func[r][c] and _mask_bit(mask, r, c):
                    cand[r][c] = not cand[r][c]
        _place_format(cand, actual_ecc, mask)
        sc = _penalty(cand)
        if sc < best_score:
            best_score = sc
            best_mat = cand

    assert best_mat is not None
    return best_mat
