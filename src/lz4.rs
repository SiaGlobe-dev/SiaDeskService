/* MIT License · Copyright (c) 2026 Elena Me · SiaPLC-AiStudio (SiaGlobe, SiaPLC) · Source: https://siaplc.ru · MANIFEST-CODE-MIT */
// lz4.rs — минимальный LZ4 block codec. Формат байт-в-байт совпадает с
// C# SiaCodecLab.Codec.Lz4Block и lz4_flex::compress_prepend_size:
// [4 байта LE размер открытых данных][LZ4 block].
// Таблица хеша и выходной буфер переиспользуются между кадрами; совпадения
// ищутся машинными словами u64, чтобы статичные области пролетали быстро.

const HASH_BITS: u32 = 16;
const HASH_SIZE: usize = 1 << HASH_BITS;
const HASH_MASK: usize = HASH_SIZE - 1;
const PRIME: u32 = 2_654_435_761;

pub struct HashTable {
    words: [i32; HASH_SIZE],
}

impl HashTable {
    pub fn new() -> Self {
        Self { words: [0; HASH_SIZE] }
    }
}

impl Default for HashTable {
    fn default() -> Self {
        Self::new()
    }
}

pub fn compress(input: &[u8]) -> Vec<u8> {
    let mut table = HashTable::new();
    let mut output = Vec::new();
    compress_into(input, &mut table, &mut output);
    output
}

//Основной путь кодера: ни таблица, ни выходной буфер не выделяются заново.
pub fn compress_into(input: &[u8], table: &mut HashTable, output: &mut Vec<u8>) {
    let n = input.len();
    output.clear();
    output.reserve(4 + n + n / 4 + n / 128 + 64);
    output.extend_from_slice(&(n as u32).to_le_bytes());

    if n == 0 {
        return;
    }

    // В C# таблица int[] инициализирована нулями, кандидат = table[hash] - 1.
    // Здесь то же самое: 0 означает «записи ещё нет».
    table.words.fill(0);
    let mut ip = 0usize;
    let mut anchor = 0usize;

    while ip + 4 <= n {
        let sequence = u32::from_le_bytes([
            input[ip],
            input[ip + 1],
            input[ip + 2],
            input[ip + 3],
        ]);
        let hash = ((sequence.wrapping_mul(PRIME) >> (32 - HASH_BITS)) as usize) & HASH_MASK;
        let candidate = table.words[hash] - 1;
        table.words[hash] = (ip + 1) as i32;

        if candidate >= 0 {
            let c = candidate as usize;
            if c < ip && ip - c <= 65535 && input[c..c + 4] == input[ip..ip + 4] {
                let mut match_length = 4usize;

                // Длинные совпадения: по 8 байт за сравнение.
                while ip + match_length + 8 <= n
                    && c + match_length + 8 <= n
                    && u64::from_ne_bytes(input[c + match_length..c + match_length + 8].try_into().unwrap())
                        == u64::from_ne_bytes(input[ip + match_length..ip + match_length + 8].try_into().unwrap())
                {
                    match_length += 8;
                }
                // Хвост и короткие совпадения — побайтово, результат идентичен.
                while ip + match_length < n
                    && c + match_length < n
                    && input[c + match_length] == input[ip + match_length]
                {
                    match_length += 1;
                }

                let literal_length = ip - anchor;
                let literal_code = literal_length.min(15) as u8;
                let match_code = match_length - 4;
                output.push((literal_code << 4) | (match_code.min(15) as u8));

                if literal_length >= 15 {
                    write_extend(output, literal_length - 15);
                }
                output.extend_from_slice(&input[anchor..ip]);

                let distance = ip - c;
                output.push(distance as u8);
                output.push((distance >> 8) as u8);

                if match_code >= 15 {
                    write_extend(output, match_code - 15);
                }

                ip += match_length;
                anchor = ip;
                continue;
            }
        }

        ip += 1;
    }

    let last_length = n - anchor;
    output.push((last_length.min(15) as u8) << 4);
    if last_length >= 15 {
        write_extend(output, last_length - 15);
    }
    output.extend_from_slice(&input[anchor..]);
}

fn write_extend(output: &mut Vec<u8>, mut rest: usize) {
    while rest >= 255 {
        output.push(255);
        rest -= 255;
    }
    output.push(rest as u8);
}

pub fn decompress(source: &[u8], offset: usize) -> Result<Vec<u8>, String> {
    if offset + 4 > source.len() {
        return Err("LZ4: нет заголовка с размером".to_string());
    }
    let size = u32::from_le_bytes([
        source[offset],
        source[offset + 1],
        source[offset + 2],
        source[offset + 3],
    ]) as usize;
    if size == 0 {
        return Ok(Vec::new());
    }

    let mut output = vec![0u8; size];
    let mut ip = offset + 4;
    let mut op = 0usize;

    while op < size {
        if ip >= source.len() {
            return Err("LZ4: неожиданный конец потока".to_string());
        }
        let token = source[ip];
        ip += 1;

        let mut literal_length = (token >> 4) as usize;
        if literal_length == 15 {
            loop {
                if ip >= source.len() {
                    return Err("LZ4: обрезана длина literals".to_string());
                }
                let add = source[ip] as usize;
                ip += 1;
                literal_length += add;
                if add != 255 {
                    break;
                }
            }
        }

        if literal_length > size - op || ip + literal_length > source.len() {
            return Err("LZ4: literals выходят за границы кадра".to_string());
        }
        output[op..op + literal_length].copy_from_slice(&source[ip..ip + literal_length]);
        ip += literal_length;
        op += literal_length;
        if op == size {
            break;
        }

        if ip + 2 > source.len() {
            return Err("LZ4: нет смещения совпадения".to_string());
        }
        let distance = source[ip] as usize | ((source[ip + 1] as usize) << 8);
        ip += 2;
        if distance == 0 || distance > op {
            return Err("LZ4: недопустимое смещение совпадения".to_string());
        }

        let mut match_length = (token & 0x0F) as usize + 4;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= source.len() {
                    return Err("LZ4: обрезана длина совпадения".to_string());
                }
                let add = source[ip] as usize;
                ip += 1;
                match_length += add;
                if add != 255 {
                    break;
                }
            }
        }
        if match_length > size - op {
            return Err("LZ4: совпадение выходит за границы кадра".to_string());
        }

        let mut from = op - distance;
        // При distance >= 8 источник не перекрывает приёмник: копируем по 8 байт.
        if distance >= 8 {
            while match_length >= 8 {
                let chunk: [u8; 8] = output[from..from + 8].try_into().unwrap();
                output[op..op + 8].copy_from_slice(&chunk);
                op += 8;
                from += 8;
                match_length -= 8;
            }
        }
        for _ in 0..match_length {
            output[op] = output[from];
            op += 1;
            from += 1;
        }
    }

    Ok(output)
}
