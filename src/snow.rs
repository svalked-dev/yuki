//! Симуляция падающего снега и его отрисовка в буфер XRGB8888.

use std::f32::consts::TAU;

/// Простой быстрый ГПСЧ (xorshift64), чтобы не тащить лишние зависимости.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Случайное число в диапазоне [0, 1).
    fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

struct Flake {
    x: f32,
    y: f32,
    /// Радиус в логических пикселях.
    radius: f32,
    /// Скорость падения в логических px/с.
    fall_speed: f32,
    twinkle_speed: f32,
    twinkle_phase: f32,
    /// Яркость 0..1 (дальние снежинки тусклее, близкие — ярче).
    brightness: f32,
}

pub struct Snow {
    flakes: Vec<Flake>,
    rng: Rng,
    time: f32,
    /// Размер поверхности в логических пикселях.
    width: f32,
    height: f32,
}

impl Snow {
    pub fn new() -> Self {
        Self {
            flakes: Vec::new(),
            rng: Rng::new(0x9E37_79B9_7F4A_7C15),
            time: 0.0,
            width: 0.0,
            height: 0.0,
        }
    }

    /// Пересоздаёт снежинки под новый размер поверхности (в логических пикселях).
    pub fn resize(&mut self, width: f32, height: f32) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }
        self.width = width;
        self.height = height;
        self.flakes.clear();

        // Плотность снега: примерно одна снежинка на 2000 логических px².
        let count = ((width * height / 2000.0).round() as usize).clamp(30, 1400);
        for _ in 0..count {
            let flake = self.make_flake(true);
            self.flakes.push(flake);
        }
    }

    fn make_flake(&mut self, initial: bool) -> Flake {
        let depth = self.rng.unit();
        let radius = 1.5;
        let fall_speed = 70.0 + depth * 65.0;
        let twinkle_speed = self.rng.range(0.6, 2.1);
        let twinkle_phase = self.rng.range(0.0, TAU);
        let brightness = 0.42 + depth * 0.58;

        let y = if initial {
            self.rng.range(-radius, self.height + radius)
        } else {
            -radius - self.rng.range(0.0, 8.0)
        };
        let x = self.rng.range(-radius, self.width + radius);

        Flake {
            x,
            y,
            radius,
            fall_speed,
            twinkle_speed,
            twinkle_phase,
            brightness,
        }
    }

    /// Продвигает симуляцию на `dt` секунд.
    pub fn update(&mut self, dt: f32) {
        if dt <= 0.0 || self.flakes.is_empty() {
            return;
        }
        self.time += dt;

        let width = self.width;
        let height = self.height;
        let rng = &mut self.rng;

        for flake in &mut self.flakes {
            let dy = flake.fall_speed * dt;
            flake.x += dy * 0.7;
            flake.y += dy;

            let margin = flake.radius + 2.0;
            if flake.y - margin > height {
                // Снежинка упала вниз — рождаем новую наверху.
                flake.y = -flake.radius;
                flake.x = rng.range(-flake.radius, width + flake.radius);
            } else if flake.x < -margin {
                flake.x = width + margin;
            } else if flake.x > width + margin {
                flake.x = -margin;
            }
        }
    }

    /// Рисует снег на чёрном фоне в буфер XRGB8888 (непрозрачный).
    ///
    /// Координаты симуляции логические, `scale` — множитель размера буфера
    /// (например, 2 для HiDPI-экранов или <1 при рендере в уменьшенный буфер
    /// с растягиванием через wp_viewport).
    pub fn render(&self, canvas: &mut [u8], buf_width: u32, buf_height: u32, scale: f32) {
        // XRGB8888: альфа не используется, чёрный фон — все байты нулевые.
        // memset (write_bytes) заметно быстрее поштучной записи пикселей.
        unsafe {
            std::ptr::write_bytes(canvas.as_mut_ptr(), 0, canvas.len());
        }

        let w = buf_width as i32;
        let h = buf_height as i32;
        if w == 0 || h == 0 || scale <= 0.0 || canvas.len() < 4 {
            return;
        }

        debug_assert_eq!(canvas.as_ptr() as usize % 4, 0);
        debug_assert_eq!(canvas.len() % 4, 0);
        // Слот wl_shm выровнен на 64 байта, а canvas может быть чуть длиннее
        // самой картинки из-за выравнивания; лишние пиксели просто нулевые.
        let pixel_count = canvas.len() / 4;
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(canvas.as_mut_ptr() as *mut u32, pixel_count)
        };

        let edge = (1.15 * scale).max(0.85);
        let inv_edge = 1.0 / edge;
        let stride = buf_width as usize;
        let t = self.time;

        for flake in &self.flakes {
            let cx = flake.x * scale;
            let cy = flake.y * scale;
            let radius = flake.radius * scale;

            // alpha = clamp((radius - dist) / edge + 0.55, 0, 1)
            // Внешняя граница ненулевой альфы и внутренняя граница полной.
            let r_out = radius + 0.55 * edge;
            let r_in = radius - 0.45 * edge;

            let reach = r_out;
            let x0 = ((cx - reach).floor() as i32).max(0);
            let x1 = ((cx + reach).ceil() as i32).min(w - 1);
            let y0 = ((cy - reach).floor() as i32).max(0);
            let y1 = ((cy + reach).ceil() as i32).min(h - 1);
            if x0 > x1 || y0 > y1 {
                continue;
            }

            // Лёгкое мерцание яркости.
            let twinkle = 0.72 + 0.28 * (t * flake.twinkle_speed + flake.twinkle_phase).sin();
            let peak = flake.brightness * twinkle * 255.0;

            let r_out2 = r_out * r_out;
            let has_inner = r_in > 0.0;
            let r_in2 = r_in * r_in;

            for y in y0..=y1 {
                let dy = y as f32 + 0.5 - cy;
                let dy2 = dy * dy;
                let row = y as usize * stride;
                for x in x0..=x1 {
                    let dx = x as f32 + 0.5 - cx;
                    let d2 = dx * dx + dy2;
                    let alpha = if has_inner && d2 <= r_in2 {
                        1.0
                    } else if d2 >= r_out2 {
                        continue;
                    } else {
                        (r_out - d2.sqrt()) * inv_edge
                    };
                    let value = (peak * alpha) as u32;
                    if value == 0 {
                        continue;
                    }
                    // XRGB8888 little-endian: B=v, G=v, R=v, X=0.
                    let packed = value * 0x0001_0101;
                    let slot = &mut pixels[row + x as usize];
                    if packed > *slot {
                        *slot = packed;
                    }
                }
            }
        }
    }
}
