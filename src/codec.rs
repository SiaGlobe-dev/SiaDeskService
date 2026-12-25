/* MIT License · Copyright (c) 2026 Elena Me · SiaPLC-AiStudio (SiaGlobe, SiaPLC) · Source: https://siaplc.ru · MANIFEST-CODE-MIT */
// codec.rs — точный порт SiaCodecLab.Codec: YCoCg-R, хрома-субдискретизация,
// XOR-дельта, LZ4. Пакет: [mode:u8][is_keyframe:u8][compress_prepend_size(delta)].

use std::time::Instant;

use crate::lz4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromaMode {
    Mode444 = 0,
    Mode422 = 1,
    Mode420 = 2,
    Mode410 = 3,
}

impl ChromaMode {
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Mode444),
            1 => Some(Self::Mode422),
            2 => Some(Self::Mode420),
            3 => Some(Self::Mode410),
            _ => None,
        }
    }

    pub fn steps(self) -> (usize, usize) {
        match self {
            Self::Mode444 => (1, 1),
            Self::Mode422 => (2, 1),
            Self::Mode420 => (2, 2),
            Self::Mode410 => (4, 2),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mode444 => "4:4:4",
            Self::Mode422 => "4:2:2",
            Self::Mode420 => "4:2:0",
            Self::Mode410 => "4:1:0",
        }
    }
}

fn planar_length(width: usize, height: usize, mode: ChromaMode) -> usize {
    let (sx, sy) = mode.steps();
    let cw = (width + sx - 1) / sx;
    let ch = (height + sy - 1) / sy;
    width * height + cw * ch * 2
}

// SWAR: число ненулевых байт в слове без побайтового цикла.
fn count_nonzero_bytes(word: u64) -> usize {
    let marked = ((word & 0x7F7F_7F7F_7F7F_7F7F).wrapping_add(0x7F7F_7F7F_7F7F_7F7F)) | word;
    (marked & 0x8080_8080_8080_8080).count_ones() as usize
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub packet: Vec<u8>,
    pub mode: ChromaMode,
    pub keyframe: bool,
    pub planar_bytes: usize,
    pub delta_bytes: usize,
    pub non_zero: usize,
    pub planar_ms: f64,
    pub delta_ms: f64,
    pub compress_ms: f64,
    pub total_ms: f64,
}

pub struct ScreenEncoder {
    width: usize,
    height: usize,
    // Буферы живут между кадрами: как output в ScreenDecoder, но для четырёх
    // последовательных представлений кадра. Ni одного выделения на кадр.
    planar: Vec<u8>,
    delta: Vec<u8>,
    previous: Vec<u8>,
    compressed: Vec<u8>,
    hash_table: lz4::HashTable,
    has_previous: bool,
    previous_mode: Option<ChromaMode>,
}

impl ScreenEncoder {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            planar: Vec::new(),
            delta: Vec::new(),
            previous: Vec::new(),
            compressed: Vec::new(),
            hash_table: lz4::HashTable::new(),
            has_previous: false,
            previous_mode: None,
        }
    }

    pub fn reset(&mut self) {
        self.has_previous = false;
        self.previous_mode = None;
    }

    pub fn encode(&mut self, bgra: &[u8], mode: ChromaMode) -> Result<EncodedFrame, String> {
        let pixels = self.width * self.height;
        if bgra.len() < pixels * 4 {
            return Err("кадр короче ожидаемого BGRA".to_string());
        }

        let total = Instant::now();
        let mut watch = Instant::now();

        let (step_x, step_y) = mode.steps();
        let planar_len = planar_length(self.width, self.height, mode);
        if self.planar.len() != planar_len {
            self.planar.resize(planar_len, 0);
        }
        let mut chroma_cursor = pixels;

        for y in 0..self.height {
            let row = y * self.width * 4;
            let store_chroma = y % step_y == 0;
            for x in 0..self.width {
                let source = row + x * 4;
                let b = bgra[source] as i32;
                let g = bgra[source + 1] as i32;
                let r = bgra[source + 2] as i32;

                let co = r - b;
                let temporary = b + (co >> 1);
                let cg = g - temporary;
                let luma = temporary + (cg >> 1);

                self.planar[y * self.width + x] = luma.clamp(0, 255) as u8;

                if store_chroma && x % step_x == 0 {
                    self.planar[chroma_cursor] = ((co >> 1) + 128).clamp(0, 255) as u8;
                    self.planar[chroma_cursor + 1] = ((cg >> 1) + 128).clamp(0, 255) as u8;
                    chroma_cursor += 2;
                }
            }
        }
        let planar_ms = watch.elapsed().as_secs_f64() * 1000.0;
        watch = Instant::now();

        let keyframe = !self.has_previous
            || self.previous.len() != self.planar.len()
            || self.previous_mode != Some(mode);

        if self.delta.len() != self.planar.len() {
            self.delta.resize(self.planar.len(), 0);
        }
        let mut non_zero = 0usize;
        let length = self.planar.len();
        let mut i = 0usize;
        // XOR и подсчёт ненулевых байт — по 8 байт за шаг u64.
        while i + 8 <= length {
            let current = u64::from_ne_bytes(self.planar[i..i + 8].try_into().unwrap());
            let word = if keyframe {
                current
            } else {
                current ^ u64::from_ne_bytes(self.previous[i..i + 8].try_into().unwrap())
            };
            self.delta[i..i + 8].copy_from_slice(&word.to_ne_bytes());
            non_zero += count_nonzero_bytes(word);
            i += 8;
        }
        while i < length {
            let value = if keyframe {
                self.planar[i]
            } else {
                self.planar[i] ^ self.previous[i]
            };
            self.delta[i] = value;
            if value != 0 {
                non_zero += 1;
            }
            i += 1;
        }
        let delta_ms = watch.elapsed().as_secs_f64() * 1000.0;
        watch = Instant::now();

        lz4::compress_into(&self.delta, &mut self.hash_table, &mut self.compressed);
        let compress_ms = watch.elapsed().as_secs_f64() * 1000.0;

        let mut packet = Vec::with_capacity(2 + self.compressed.len());
        packet.push(mode as u8);
        packet.push(if keyframe { 1 } else { 0 });
        packet.extend_from_slice(&self.compressed);

        // Следующий кадр сравнивается с только что закодированным.
        std::mem::swap(&mut self.planar, &mut self.previous);
        self.has_previous = true;
        self.previous_mode = Some(mode);

        Ok(EncodedFrame {
            packet,
            mode,
            keyframe,
            planar_bytes: planar_len,
            delta_bytes: planar_len,
            non_zero,
            planar_ms,
            delta_ms,
            compress_ms,
            total_ms: total.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

/// Тайловая сетка: у каждого таила (tx, ty) свой ScreenEncoder с отдельной
/// XOR-историей. Кодируются только изменившиеся тайлы relative к прошлому кадру.
pub struct TileGridEncoder {
    width: usize,
    height: usize,
    tile_w: usize,
    tile_h: usize,
    cols: usize,
    rows: usize,
    /// Один кодер на тайл, индекс = ty * cols + tx. None — тайл ещё не кодировался.
    encoders: Vec<Option<ScreenEncoder>>,
    previous_mode: Option<ChromaMode>,
}

impl TileGridEncoder {
    pub fn new(width: usize, height: usize, tile_w: usize, tile_h: usize) -> Self {
        let cols = (width + tile_w - 1) / tile_w;
        let rows = (height + tile_h - 1) / tile_h;
        Self {
            width,
            height,
            tile_w,
            tile_h,
            cols,
            rows,
            encoders: (0..cols * rows).map(|_| None).collect(),
            previous_mode: None,
        }
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn tile_w(&self) -> usize {
        self.tile_w
    }

    pub fn tile_h(&self) -> usize {
        self.tile_h
    }

    pub fn reset(&mut self) {
        for enc in self.encoders.iter_mut() {
            if let Some(e) = enc {
                e.reset();
            }
        }
        self.previous_mode = None;
    }

    fn tile_index(tx: usize, ty: usize, cols: usize) -> usize {
        ty * cols + tx
    }

    /// Кодирует один тайл из полного кадра bgra_full (stride = frame_w * 4).
    /// Возвращает пакет кодека и флаг keyframe. Каждый тайл кодируется со своей
    /// XOR-историей, поэтому первый вызов для тайла — ключевой, последующие — дельты.
    pub fn encode_tile(
        &mut self,
        tx: usize,
        ty: usize,
        bgra_full: &[u8],
        frame_w: usize,
        frame_h: usize,
        mode: ChromaMode,
    ) -> Result<EncodedFrame, String> {
        let tile_w = ((tx + 1) * self.tile_w).min(frame_w) - tx * self.tile_w;
        let tile_h = ((ty + 1) * self.tile_h).min(frame_h) - ty * self.tile_h;

        // Вырезаем тайл из полного кадра в линейный буфер (stride tile_w * 4).
        let mut tile_bgra = Vec::with_capacity(tile_w * tile_h * 4);
        for row in 0..tile_h {
            let src_start = ((ty * self.tile_h + row) * frame_w + tx * self.tile_w) * 4;
            tile_bgra.extend_from_slice(&bgra_full[src_start..src_start + tile_w * 4]);
        }

        let idx = Self::tile_index(tx, ty, self.cols);
        let encoder = self.encoders[idx].get_or_insert_with(|| {
            ScreenEncoder::new(tile_w, tile_h)
        });

        let encoded = encoder
            .encode(&tile_bgra, mode)
            .map_err(|error| format!("кодер тайла {}×{}: {}", tx, ty, error))?;

        Ok(EncodedFrame {
            packet: encoded.packet,
            mode,
            keyframe: encoded.keyframe,
            planar_bytes: encoded.planar_bytes,
            delta_bytes: encoded.delta_bytes,
            non_zero: encoded.non_zero,
            planar_ms: encoded.planar_ms,
            delta_ms: encoded.delta_ms,
            compress_ms: encoded.compress_ms,
            total_ms: encoded.total_ms,
        })
    }

    /// Проверяет, изменился ли тайл relative к предыдущему кадру.
    pub fn tile_changed(
        current: &[u8],
        previous: &[u8],
        width: usize,
        _height: usize,
        tx: usize,
        ty: usize,
        w: usize,
        h: usize,
    ) -> bool {
        for row in 0..h {
            let src = ((ty + row) * width + tx) * 4;
            for col in 0..w * 4 {
                if current[src + col] != previous[src + col] {
                    return true;
                }
            }
        }
        false
    }
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub bgra: Vec<u8>,
    pub mode: ChromaMode,
    pub keyframe: bool,
    pub decompress_ms: f64,
    pub reconstruct_ms: f64,
}

pub struct ScreenDecoder {
    width: usize,
    height: usize,
    output: Vec<u8>,
    previous: Option<Vec<u8>>,
    previous_mode: Option<ChromaMode>,
}

impl ScreenDecoder {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            output: vec![0u8; width * height * 4],
            previous: None,
            previous_mode: None,
        }
    }

    pub fn reset(&mut self) {
        self.previous = None;
        self.previous_mode = None;
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<DecodedFrame, String> {
        if packet.len() < 6 {
            return Err("пакет кодека слишком короткий".to_string());
        }
        let mode = ChromaMode::from_byte(packet[0])
            .ok_or_else(|| format!("неизвестный режим цветности: {}", packet[0]))?;
        let keyframe = packet[1] == 1;

        let start = Instant::now();
        let delta = lz4::decompress(packet, 2)?;
        let decompress_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();

        let reset = keyframe
            || self.previous.is_none()
            || self.previous.as_ref().map(|p| p.len()) != Some(delta.len())
            || self.previous_mode != Some(mode);

        if reset {
            self.previous = Some(delta.clone());
        } else {
            let previous = self.previous.as_mut().unwrap();
            for i in 0..delta.len() {
                previous[i] ^= delta[i];
            }
        }
        self.previous_mode = Some(mode);
        let planar = self.previous.as_ref().unwrap();

        let pixels = self.width * self.height;
        let (step_x, step_y) = mode.steps();
        let chroma_stride = (self.width + step_x - 1) / step_x;
        let chroma_offset = pixels;

        for y in 0..self.height {
            let cy = y / step_y;
            let row = y * self.width;
            let output_row = y * self.width * 4;
            for x in 0..self.width {
                let cx = x / step_x;
                let luma = planar[row + x] as i32;
                let chroma_index = chroma_offset + (cy * chroma_stride + cx) * 2;
                let co = (planar[chroma_index] as i32 - 128) << 1;
                let cg = (planar[chroma_index + 1] as i32 - 128) << 1;

                let temporary = luma - (cg >> 1);
                let g = cg + temporary;
                let b = temporary - (co >> 1);
                let r = b + co;

                let index = output_row + x * 4;
                self.output[index] = b.clamp(0, 255) as u8;
                self.output[index + 1] = g.clamp(0, 255) as u8;
                self.output[index + 2] = r.clamp(0, 255) as u8;
                self.output[index + 3] = 255;
            }
        }

        Ok(DecodedFrame {
            bgra: self.output.clone(),
            mode,
            keyframe,
            decompress_ms,
            reconstruct_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }
}
