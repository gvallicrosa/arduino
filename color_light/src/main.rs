//! BLE controlled WS2812B light.
//!
//! - advertises as `led_light_<figure>` with one custom GATT service
//! - `mode` characteristic (1 byte, read/write): 0 = rainbow, 1 = fixed, 2 = pulsating,
//!   3 = candle, 4 = fade between two colors, 5 = twinkle
//! - `color` characteristic (3 bytes RGB, read/write): color used by every mode but rainbow
//! - `color2`, `brightness` and speed characteristics (read/write), see `LightService` and the
//!   README
//! - `power` and `timer` characteristics: turn the light off now, or after a while (sleep timer)
//! - a connection with no writes for `IDLE_DISCONNECT` is dropped
//! - the name can be changed; phones see the new one from the next time the light advertises
//! - the settings are saved to flash once they haven't changed for `SAVE_DELAY`
//!
//! The LED count and name are chosen per figure with a cargo feature (see `Cargo.toml`).

#![no_std]
#![no_main]

mod storage;

use core::{
    cell::{Cell, RefCell},
    fmt::Write,
    ops::RangeInclusive,
    sync::atomic::{AtomicBool, Ordering},
};

use embassy_executor::Spawner;
use embassy_futures::{
    join::join,
    select::{Either, select},
};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};
use embassy_time::{Duration, Instant, Ticker, Timer};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    Async,
    clock::CpuClock,
    efuse,
    gpio::Level,
    interrupt::Priority,
    rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator},
    time::Rate,
    timer::timg::TimerGroup,
};
use esp_bootloader_esp_idf::partitions;
use esp_hal::peripherals::{FLASH, GPIO33, RMT};
use esp_rtos::embassy::InterruptExecutor;
use static_cell::StaticCell;
use esp_storage::{FlashStorage, FlashStorageError};
use esp_radio::ble::controller::BleConnector;
use log::{error, info, warn};
use smart_leds::RGB8;
use trouble_host::{
    attribute::{AttributeTable, Service},
    prelude::*,
};

esp_bootloader_esp_idf::esp_app_desc!();

// ---------------------------------------------------------------------------
// Build configuration
// ---------------------------------------------------------------------------

/// LEDs on the strip until the number is set over BLE. No figure has fewer, and LEDs beyond the
/// number stay dark, so a new light works and stays within the power budget before it is set up.
const LEDS_DEFAULT: u8 = 5;
/// Most LEDs supported. A frame takes 30 us per LED plus the reset and has to fit in `FRAME_MS`;
/// each LED also takes ~120 bytes of RAM.
const LEDS_MAX: usize = 60;
const LEDS_RANGE: RangeInclusive<u8> = 1..=LEDS_MAX as u8;

/// Bluetooth name until one is set: this and the last 4 digits of the BLE address
/// (`led_light_6708`), to tell several lights apart.
const NAME_PREFIX: &str = "led_light_";
/// Longest Bluetooth name, in bytes of UTF-8. It is the limit of trouble-host for the GAP name; the
/// scan response has room for 29.
const NAME_MAX: usize = 22;

/// Current available for the LEDs: 500 mA from USB minus ~150 mA for the ESP32 with BLE.
/// Raise it if the figure is powered from something stronger than plain USB.
const LED_BUDGET_MA: u32 = 350;
/// Worst case draw of one LED at full white: 20 mA per channel (WS2812B datasheet).
const LED_FULL_WHITE_MA: u32 = 60;
/// Output scale at 100 % brightness, in 1/65536 of full output: the most `LED_BUDGET_MA` allows
/// with all `leds` at full white. Brightness is a percentage of this, so no setting can exceed
/// the budget.
///
///   | LEDs   | 100 % = full output x |
///   |--------|-----------------------|
///   | 1 to 5 | 1                     |
///   | 15     | 0.39                  |
///   | 22     | 0.27                  |
///   | 60     | 0.10                  |
///
/// Conservative: real LEDs often draw 12-15 mA per channel and rainbow mode has at most two
/// channels on.
fn brightness_max_scale(leds: u8) -> u32 {
    (65536 * LED_BUDGET_MA / (leds as u32 * LED_FULL_WHITE_MA)).min(65536)
}
/// Brightness at boot, in percent of `brightness_max_scale`.
const BRIGHTNESS_DEFAULT: u8 = 25;
/// Accepted brightness values, in percent.
const BRIGHTNESS_RANGE: RangeInclusive<u8> = 1..=100;

/// Lowest value reached by the pulsating mode (0-255).
const PULSE_MIN: u8 = 100;
/// Duration of one full pulse (dim -> bright -> dim) at 100 % speed.
const PULSE_PERIOD_MS: u64 = 6_200;
/// Duration of one full trip around the color wheel in rainbow mode at 100 % speed.
const RAINBOW_PERIOD_MS: u64 = 25_600;
/// Part of the color wheel shown along the strip in rainbow mode at boot, in degrees
/// (360 = whole wheel, 0 = all LEDs the same color). The strip is a window over the rainbow that
/// slides by one full wheel per rainbow period.
const RAINBOW_SPAN_DEFAULT: u16 = 90;
const RAINBOW_SPAN_RANGE: RangeInclusive<u16> = 0..=360;
/// Duration of one full fade (first color -> second color -> first color) at 100 % speed.
const FADE_PERIOD_MS: u64 = 12_000;
/// Twinkle mode: LEDs glow at `TWINKLE_MIN` (0-255) and now and then one flares up to full and
/// back down over `TWINKLE_MS`. Each LED waits `TWINKLE_GAP_MS` on average between flares. Both
/// times are for 100 % speed.
const TWINKLE_MIN: u8 = 90;
const TWINKLE_MS: u64 = 2_000;
const TWINKLE_GAP_MS: u64 = 6_000;
/// Candle mode: the flame level (0-255) wanders between `CANDLE_CALM_MIN` and full, with a dip
/// down to `CANDLE_DIP_MIN` for one in `CANDLE_DIP_ONE_IN` new targets. Each LED adds its own
/// small variation, down to `CANDLE_LED_MIN`. Dimmer means redder, like a real flame.
const CANDLE_CALM_MIN: u8 = 225;
const CANDLE_DIP_MIN: u8 = 170;
const CANDLE_DIP_ONE_IN: u32 = 40;
const CANDLE_LED_MIN: u8 = 235;
/// How long the flame and each LED keep a target before picking a new one, in frames.
const CANDLE_FLAME_HOLD: RangeInclusive<u32> = ms_to_frames(40)..=ms_to_frames(160);
const CANDLE_LED_HOLD: RangeInclusive<u32> = ms_to_frames(60)..=ms_to_frames(300);
/// Animation speeds are a percentage of the periods above (200 = twice as fast).
const SPEED_DEFAULT: u16 = 100;
/// Accepted speeds. The upper bound also keeps `cycle_fraction` from overflowing.
const SPEED_RANGE: RangeInclusive<u16> = 10..=1000;
/// Turning the light on or off fades over this long.
const POWER_FADE_MS: u64 = 500;
/// The sleep timer fades the light out over its last minute (all of it if it is shorter).
const TIMER_FADE_MS: u64 = 60_000;
/// Time between LED frames. Kept short (200 Hz) so temporal dithering is not visible.
const FRAME_MS: u64 = 5;

const fn ms_to_frames(ms: u64) -> u32 {
    (ms / FRAME_MS) as u32
}

/// Light service UUID `937312e0-2354-11eb-9f10-fbc30a62cf38`, little-endian for advertising.
const LIGHT_SERVICE_UUID_LE: [u8; 16] = [
    0x38, 0xcf, 0x62, 0x0a, 0xc3, 0xfb, 0x10, 0x9f, 0xeb, 0x11, 0x54, 0x23, 0xe0, 0x12, 0x73, 0x93,
];
const INITIAL_COLOR: [u8; 3] = [255, 0, 0];
/// Second color of the fade mode.
const INITIAL_COLOR2: [u8; 3] = [0, 0, 255];
/// A connection with no writes for this long is dropped. Only one central can be connected at a
/// time, so this keeps a forgotten client (e.g. a browser tab left open) from locking others out.
const IDLE_DISCONNECT: Duration = Duration::from_secs(120);
/// The settings are saved, to be used at the next boot, once they haven't changed for this long.
const SAVE_DELAY: Duration = Duration::from_secs(60 * 60);
/// A new number of LEDs or name is saved much sooner: they are set once, when the light is built.
const SETUP_SAVE_DELAY: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------
// Shared state between BLE and the LED task
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Rainbow = 0,
    Fixed = 1,
    Pulsating = 2,
    Candle = 3,
    Fade = 4,
    Twinkle = 5,
}

impl Mode {
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Mode::Rainbow),
            1 => Some(Mode::Fixed),
            2 => Some(Mode::Pulsating),
            3 => Some(Mode::Candle),
            4 => Some(Mode::Fade),
            5 => Some(Mode::Twinkle),
            _ => None,
        }
    }
}

/// Everything the BLE client can change. Written by the GATT handler, read by the LED task
/// every frame.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Settings {
    mode: Mode,
    /// Used by every mode but rainbow.
    color: RGB8,
    /// Second color of the fade mode.
    color2: RGB8,
    /// Percent of `brightness_max_scale`.
    brightness: u8,
    /// Percent of the speed set by `RAINBOW_PERIOD_MS`.
    rainbow_speed: u16,
    /// Degrees of the color wheel shown along the strip.
    rainbow_span: u16,
    /// Percent of the speed set by `PULSE_PERIOD_MS`.
    pulse_speed: u16,
    /// Percent of the speed set by `FADE_PERIOD_MS`.
    fade_speed: u16,
    /// Percent of the speed set by `TWINKLE_MS` and `TWINKLE_GAP_MS`.
    twinkle_speed: u16,
    /// LEDs on the strip.
    leds: u8,
}

impl Settings {
    /// First byte of the saved settings. Change it if the layout changes in a way that makes older
    /// saves unreadable.
    const FORMAT: u8 = 1;

    /// The settings as saved to flash.
    fn to_bytes(self) -> [u8; storage::PAYLOAD] {
        let (c, c2) = (self.color, self.color2);
        let mut b = [0; storage::PAYLOAD];
        b[..9].copy_from_slice(&[
            Self::FORMAT, self.mode as u8, c.r, c.g, c.b, c2.r, c2.g, c2.b, self.brightness,
        ]);
        let numbers = [
            self.rainbow_speed, self.rainbow_span, self.pulse_speed, self.fade_speed,
            self.twinkle_speed,
        ];
        for (b, n) in b[9..].chunks_exact_mut(2).zip(numbers) {
            b.copy_from_slice(&n.to_le_bytes());
        }
        b[19] = self.leds;
        b
    }

    /// Settings read from flash, `None` if they are not valid for this firmware.
    fn from_bytes(b: &[u8; storage::PAYLOAD]) -> Option<Self> {
        let number = |i: usize| u16::from_le_bytes([b[9 + 2 * i], b[10 + 2 * i]]);
        let s = Self {
            mode: Mode::from_byte(b[1])?,
            color: rgb8([b[2], b[3], b[4]]),
            color2: rgb8([b[5], b[6], b[7]]),
            brightness: b[8],
            rainbow_speed: number(0),
            rainbow_span: number(1),
            pulse_speed: number(2),
            fade_speed: number(3),
            twinkle_speed: number(4),
            // 0 in saves from before the number of LEDs was a setting.
            leds: if b[19] == 0 { LEDS_DEFAULT } else { b[19] },
        };
        let speeds = [s.rainbow_speed, s.pulse_speed, s.fade_speed, s.twinkle_speed];
        let valid = b[0] == Self::FORMAT
            && BRIGHTNESS_RANGE.contains(&s.brightness)
            && RAINBOW_SPAN_RANGE.contains(&s.rainbow_span)
            && LEDS_RANGE.contains(&s.leds)
            && speeds.iter().all(|v| SPEED_RANGE.contains(v));
        valid.then_some(s)
    }
}

const fn rgb8([r, g, b]: [u8; 3]) -> RGB8 {
    RGB8 { r, g, b }
}

/// Raised when a setting or the name changes, for `save_task`.
static SETTINGS_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Values at boot if there are no saved ones.
static SETTINGS: Mutex<CriticalSectionRawMutex, Cell<Settings>> = Mutex::new(Cell::new(Settings {
    mode: Mode::Rainbow,
    color: rgb8(INITIAL_COLOR),
    color2: rgb8(INITIAL_COLOR2),
    brightness: BRIGHTNESS_DEFAULT,
    rainbow_speed: SPEED_DEFAULT,
    rainbow_span: RAINBOW_SPAN_DEFAULT,
    pulse_speed: SPEED_DEFAULT,
    fade_speed: SPEED_DEFAULT,
    twinkle_speed: SPEED_DEFAULT,
    leds: LEDS_DEFAULT,
}));

fn update_settings(f: impl FnOnce(&mut Settings)) {
    let (s, changed) = SETTINGS.lock(|cell| {
        let before = cell.get();
        let mut s = before;
        f(&mut s);
        cell.set(s);
        (s, s != before)
    });
    if changed {
        SETTINGS_CHANGED.signal(());
    }
    // Changing how the light looks turns it on (the sleep timer keeps running).
    update_power(Instant::now(), |p| p.on = true);
    info!("[gatt] {s:?}");
}

/// Bluetooth name set by the user, UTF-8 padded with zeros. All zeros = none, use the default.
type NameBytes = [u8; NAME_MAX];
type Name = HeaplessString<NAME_MAX>;

static CUSTOM_NAME: Mutex<CriticalSectionRawMutex, Cell<NameBytes>> =
    Mutex::new(Cell::new([0; NAME_MAX]));

/// The name in `data` padded with zeros, `None` if it is too long, not UTF-8 or has control
/// characters.
fn name_bytes(data: &[u8]) -> Option<NameBytes> {
    let name = core::str::from_utf8(data).ok()?;
    if name.contains(char::is_control) {
        return None;
    }
    let mut b = [0; NAME_MAX];
    b.get_mut(..data.len())?.copy_from_slice(data);
    Some(b)
}

fn name_text(b: &NameBytes) -> &str {
    core::str::from_utf8(b).unwrap_or_default().trim_end_matches('\0')
}

/// The Bluetooth name of the light.
fn light_name() -> Name {
    let custom = CUSTOM_NAME.lock(Cell::get);
    let mut name = Name::new();
    let written = match name_text(&custom) {
        "" => {
            // Little-endian: the last digits, as phones show the address, come first.
            let address = static_random_address();
            let [low, high, ..] = address.addr.raw() else { unreachable!() };
            write!(name, "{NAME_PREFIX}{high:02X}{low:02X}")
        }
        custom => name.write_str(custom),
    };
    written.expect("name fits");
    name
}

/// On/off and the sleep timer. Kept apart from `Settings`: the light always boots on, with no
/// timer.
#[derive(Clone, Copy)]
struct Power {
    on: bool,
    /// When the sleep timer turns the light off, `None` without a timer. Always `None` while off.
    off_at: Option<Instant>,
}

static POWER: Mutex<CriticalSectionRawMutex, Cell<Power>> =
    Mutex::new(Cell::new(Power { on: true, off_at: None }));

/// Change the power state at `now`. A sleep timer that has run out turns the light off first.
fn update_power(now: Instant, f: impl FnOnce(&mut Power)) -> Power {
    let (p, ran_out) = POWER.lock(|cell| {
        let mut p = cell.get();
        let ran_out = p.off_at.is_some_and(|t| t <= now);
        if ran_out {
            p = Power { on: false, off_at: None };
        }
        f(&mut p);
        cell.set(p);
        (p, ran_out)
    });
    if ran_out {
        info!("[power] sleep timer ran out, light off");
    }
    p
}

/// Power state at `now`.
fn power(now: Instant) -> Power {
    update_power(now, |_| ())
}

/// Turn the light on or off. Turning it off cancels the sleep timer.
fn set_power(on: bool) {
    update_power(Instant::now(), |p| {
        p.on = on;
        if !on {
            p.off_at = None;
        }
    });
    info!("[gatt] light {}", if on { "on" } else { "off" });
}

/// Start the sleep timer: the light turns on now and off in `secs`. 0 cancels the timer.
fn set_timer(secs: u16) {
    let now = Instant::now();
    update_power(now, |p| {
        if secs == 0 {
            p.off_at = None;
        } else {
            *p = Power { on: true, off_at: Some(now + Duration::from_secs(secs.into())) };
        }
    });
    info!("[gatt] sleep timer {secs} s");
}

/// Seconds left on the sleep timer, rounded up. 0 without a timer.
fn timer_left_secs(p: Power, now: Instant) -> u16 {
    p.off_at.map_or(0, |t| {
        let ms = t.saturating_duration_since(now).as_millis();
        ms.div_ceil(1000).min(u16::MAX.into()) as u16
    })
}

// ---------------------------------------------------------------------------
// Saved settings
// ---------------------------------------------------------------------------

/// Part of the NVS partition, which nothing else uses in this firmware.
struct FlashArea {
    flash: &'static RefCell<FlashStorage<'static>>,
    start: u32,
}

impl storage::Flash for FlashArea {
    type Error = FlashStorageError;

    fn read(&mut self, offset: u32, slot: &mut storage::Slot) -> Result<(), Self::Error> {
        self.flash.borrow_mut().read_nor(self.start + offset, &mut slot.0)
    }

    fn write(&mut self, offset: u32, slot: &storage::Slot) -> Result<(), Self::Error> {
        self.flash.borrow_mut().write_nor(self.start + offset, &slot.0)
    }

    fn erase(&mut self, offset: u32) -> Result<(), Self::Error> {
        let from = self.start + offset;
        self.flash.borrow_mut().erase(from, from + storage::SECTOR_SIZE)
    }
}

/// Where the settings and the name are saved: one after the other, from the start of the partition.
struct Stores {
    settings: storage::Store<FlashArea>,
    name: storage::Store<FlashArea>,
}

/// Load the saved settings and name, if any, into `SETTINGS` and `CUSTOM_NAME`. Returns where to
/// save them, `None` if that is not possible: the light works, but always boots with the defaults.
#[inline(never)] // keeps the partition table buffer out of the main task
fn load_saved(flash: FLASH<'static>) -> Option<Stores> {
    static FLASH_STORAGE: StaticCell<RefCell<FlashStorage<'static>>> = StaticCell::new();
    let flash = FLASH_STORAGE.init(RefCell::new(FlashStorage::new(flash)));
    let mut table = [0; partitions::PARTITION_TABLE_MAX_LEN];
    let nvs = partitions::PartitionType::Data(partitions::DataPartitionSubType::Nvs);
    let partition = partitions::read_partition_table(flash.get_mut(), &mut table)
        .and_then(|table| table.find_partition(nvs));
    let start = match partition {
        Ok(Some(p)) if p.len() >= 2 * storage::AREA_SIZE => p.offset(),
        other => {
            warn!("[save] no usable NVS partition ({other:?}), settings won't be saved");
            return None;
        }
    };
    let flash = &*flash;
    let open = |start| storage::Store::open(FlashArea { flash, start });
    let opened = open(start).and_then(|s| Ok((s, open(start + storage::AREA_SIZE)?)));
    let ((settings, saved_settings), (name, saved_name)) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            warn!("[save] can't read flash ({e:?}), settings won't be saved");
            return None;
        }
    };
    match saved_settings.map(|b| Settings::from_bytes(&b)) {
        Some(Some(s)) => {
            SETTINGS.lock(|cell| cell.set(s));
            info!("[save] loaded {s:?}");
        }
        Some(None) => warn!("[save] saved settings are not valid, using the defaults"),
        None => info!("[save] no saved settings, using the defaults"),
    }
    if let Some(b) = saved_name {
        CUSTOM_NAME.lock(|cell| cell.set(b));
    }
    Some(Stores { settings, name })
}

/// Save the settings once nothing has changed for `SAVE_DELAY`, or `SETUP_SAVE_DELAY` if the
/// number of LEDs is one of the changes. The name is saved apart, after `SETUP_SAVE_DELAY`.
#[embassy_executor::task]
async fn save_task(mut stores: Stores) {
    let mut saved = SETTINGS.lock(Cell::get);
    let mut saved_name = CUSTOM_NAME.lock(Cell::get);
    loop {
        let s = SETTINGS.lock(Cell::get);
        let name = CUSTOM_NAME.lock(Cell::get);
        if s == saved && name == saved_name {
            SETTINGS_CHANGED.wait().await;
            continue;
        }
        let setup = name != saved_name || s.leds != saved.leds;
        let delay = if setup { SETUP_SAVE_DELAY } else { SAVE_DELAY };
        // Every change starts the wait again.
        if let Either::First(()) = select(SETTINGS_CHANGED.wait(), Timer::after(delay)).await {
            continue;
        }
        let result = if name != saved_name {
            save("name", &mut stores.name, &name).await.map(|()| saved_name = name)
        } else {
            save("settings", &mut stores.settings, &s.to_bytes()).await.map(|()| saved = s)
        };
        if let Err(e) = result {
            warn!("[save] can't save: {e:?}, trying again later");
            Timer::after(SAVE_DELAY).await;
        }
    }
}

/// Save `payload` with the LED task paused.
///
/// Interrupts are off while flash is written (~1 ms, ~50 ms if a sector is erased), so the LED task
/// could not refill the RMT and the last LEDs would show garbage. The LEDs keep their colors while
/// no frame is sent.
async fn save(
    what: &str,
    store: &mut storage::Store<FlashArea>,
    payload: &[u8; storage::PAYLOAD],
) -> Result<(), storage::SaveError<FlashStorageError>> {
    let erases = store.save_erases();
    LED_PAUSE.store(true, Ordering::Relaxed);
    LED_PAUSED.wait().await;
    let start = Instant::now();
    let result = store.save(payload);
    let took = start.elapsed().as_micros();
    LED_PAUSE.store(false, Ordering::Relaxed);
    LED_RESUME.signal(());
    if result.is_ok() {
        info!("[save] {what} saved in {took} us (erased: {erases})");
    }
    result
}

/// Asks the LED task to stop between two frames. It answers with `LED_PAUSED` and waits for
/// `LED_RESUME`.
static LED_PAUSE: AtomicBool = AtomicBool::new(false);
static LED_PAUSED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static LED_RESUME: Signal<CriticalSectionRawMutex, ()> = Signal::new();

// ---------------------------------------------------------------------------
// Main: hardware setup + BLE
// ---------------------------------------------------------------------------

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(size: 72 * 1024);

    // Scheduler must run before the radio is initialized.
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    // Before the LEDs start, so they show the saved settings from the first frame.
    if let Some(stores) = load_saved(peripherals.FLASH) {
        spawner.spawn(save_task(stores).unwrap());
    }

    // LEDs. The task runs on a high priority interrupt executor, not the main one shared with BLE:
    // frames longer than the RMT memory (448 pulses = 18 LEDs) are refilled from the task mid-frame,
    // and a late refill sends stale data to the last LEDs (wrong colors, flicker).
    static LED_EXECUTOR: StaticCell<InterruptExecutor<2>> = StaticCell::new();
    let led_executor = LED_EXECUTOR.init(InterruptExecutor::new(peripherals.FROM_CPU_INTR2));
    led_executor
        .start(Priority::max())
        .spawn(led_task(peripherals.RMT, peripherals.GPIO33).unwrap());
    info!("LED task started with {} LEDs", SETTINGS.lock(Cell::get).leds);

    // BLE
    let connector = BleConnector::new(peripherals.BT, Default::default()).expect("BLE init");
    let controller: ExternalController<_, 1> = ExternalController::new(connector);
    ble_run(controller).await
}

// ---------------------------------------------------------------------------
// BLE
// ---------------------------------------------------------------------------

const CONNECTIONS_MAX: usize = 1;
const L2CAP_CHANNELS_MAX: usize = 2; // signal + att

#[gatt_server]
struct Server {
    light: LightService,
}

/// Mode and color UUIDs are kept from the previous firmware so existing clients keep working.
/// Multi-byte numbers are little-endian. The initial values are replaced at boot by `publish`.
#[gatt_service(uuid = "937312e0-2354-11eb-9f10-fbc30a62cf38")]
struct LightService {
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Light Mode")]
    #[characteristic(uuid = "937312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = 0)]
    mode: u8,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Light Color")]
    #[characteristic(uuid = "987312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = INITIAL_COLOR)]
    color: [u8; 3],
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Brightness (%)")]
    #[characteristic(uuid = "9a7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = BRIGHTNESS_DEFAULT)]
    brightness: u8,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Rainbow Speed (%)")]
    #[characteristic(uuid = "9b7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = SPEED_DEFAULT)]
    rainbow_speed: u16,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Rainbow Span (deg)")]
    #[characteristic(uuid = "9c7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = RAINBOW_SPAN_DEFAULT)]
    rainbow_span: u16,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Pulse Speed (%)")]
    #[characteristic(uuid = "9d7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = SPEED_DEFAULT)]
    pulse_speed: u16,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Second Color")]
    #[characteristic(uuid = "9e7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = INITIAL_COLOR2)]
    color2: [u8; 3],
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Fade Speed (%)")]
    #[characteristic(uuid = "9f7312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = SPEED_DEFAULT)]
    fade_speed: u16,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Twinkle Speed (%)")]
    #[characteristic(uuid = "a07312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = SPEED_DEFAULT)]
    twinkle_speed: u16,
    /// 1 = on, 0 = off. Read value refreshed on every read, see `gatt_events`.
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Power")]
    #[characteristic(uuid = "a17312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = 1)]
    power: u8,
    /// Seconds until the light turns off, 0 = no timer. Read value refreshed on every read.
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Sleep Timer (s)")]
    #[characteristic(uuid = "a27312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = 0)]
    timer: u16,
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Number of LEDs")]
    #[characteristic(uuid = "a37312e0-2354-11eb-9f10-fbc30a62cf38", read, write, value = LEDS_DEFAULT)]
    leds: u8,
    /// Reads as the name in use; writing an empty one goes back to the default. See `publish_name`.
    #[descriptor(uuid = descriptors::CHARACTERISTIC_USER_DESCRIPTION, read, value = "Name")]
    #[characteristic(uuid = "a47312e0-2354-11eb-9f10-fbc30a62cf38", read, write)]
    name: Name,
}

async fn ble_run<C: Controller>(controller: C) -> ! {
    let address = static_random_address();
    info!("BLE address {address:?}, name {}", light_name());

    let mut resources: HostResources<_, DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    // The GAP service is built here because the one of `Server::new_with_config` has a fixed name.
    let mut gap_name_value = [0; NAME_MAX];
    let mut table = AttributeTable::new();
    let mut gap = table.add_service(Service::new(service::GAP));
    let gap_name: Characteristic<Name> = gap
        .add_characteristic(
            characteristic::DEVICE_NAME,
            [CharacteristicProp::Read],
            Name::new(),
            &mut gap_name_value,
        )
        .build();
    gap.add_characteristic_ro(
        characteristic::APPEARANCE,
        &appearance::light_fixtures::GENERIC_LIGHT_FIXTURES,
    );
    gap.build();
    table.add_service(Service::new(service::GATT));
    let server = Server::new(table);
    if let Err(e) = publish(&server, SETTINGS.lock(Cell::get))
        .and_then(|()| publish_name(&server, &gap_name))
    {
        warn!("[gatt] can't set the initial values: {e:?}");
    }

    let host = async {
        loop {
            if let Err(e) = runner.run().await {
                error!("[ble] host error: {e:?}");
                Timer::after_secs(1).await;
            }
        }
    };

    let app = async {
        loop {
            match advertise(&mut peripheral, &server).await {
                Ok(conn) => gatt_events(&server, &gap_name, &conn).await,
                Err(e) => {
                    warn!("[adv] error: {e:?}, retrying");
                    Timer::after_secs(1).await;
                }
            }
        }
    };

    join(host, app).await;
    unreachable!()
}

/// Make the characteristics read as `s`.
fn publish(server: &Server<'_>, s: Settings) -> Result<(), Error> {
    let light = &server.light;
    server.set(&light.mode, &(s.mode as u8))?;
    server.set(&light.color, &[s.color.r, s.color.g, s.color.b])?;
    server.set(&light.color2, &[s.color2.r, s.color2.g, s.color2.b])?;
    server.set(&light.brightness, &s.brightness)?;
    server.set(&light.rainbow_speed, &s.rainbow_speed)?;
    server.set(&light.rainbow_span, &s.rainbow_span)?;
    server.set(&light.pulse_speed, &s.pulse_speed)?;
    server.set(&light.fade_speed, &s.fade_speed)?;
    server.set(&light.twinkle_speed, &s.twinkle_speed)?;
    server.set(&light.leds, &s.leds)
}

/// Make the name characteristics, ours and the standard one (GAP), read as the name in use.
/// Phones also see it when scanning, from the next time the light advertises.
fn publish_name(server: &Server<'_>, gap_name: &Characteristic<Name>) -> Result<(), Error> {
    let name = light_name();
    server.set(&server.light.name, &name)?;
    server.set(gap_name, &name)
}

/// Static random address derived from the chip MAC, so it is stable across reboots.
fn static_random_address() -> Address {
    let mac = efuse::base_mac_address();
    let mac = mac.as_bytes();
    let mut addr = [0u8; 6];
    for (i, b) in addr.iter_mut().enumerate() {
        *b = mac[5 - i]; // BLE addresses are little-endian
    }
    addr[5] |= 0xC0; // two top bits set = static random address
    Address::random(addr)
}

async fn advertise<'values, 'server, C: Controller>(
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    server: &'server Server<'values>,
) -> Result<GattConnection<'values, 'server, DefaultPacketPool>, BleHostError<C::Error>> {
    // Flags + 128-bit UUID fill the advertising packet; the name goes in the scan response.
    let mut adv_data = [0; 31];
    let adv_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteServiceUuids128(&[LIGHT_SERVICE_UUID_LE]),
        ],
        &mut adv_data[..],
    )?;
    let name = light_name();
    let mut scan_data = [0; 31];
    let scan_len = AdStructure::encode_slice(
        &[AdStructure::CompleteLocalName(name.as_bytes())],
        &mut scan_data[..],
    )?;

    let advertiser = peripheral
        .advertise(
            &Default::default(),
            Advertisement::ConnectableScannableUndirected {
                adv_data: &adv_data[..adv_len],
                scan_data: &scan_data[..scan_len],
            },
        )
        .await?;
    info!("[adv] advertising");
    let conn = advertiser.accept().await?.with_attribute_server(server)?;
    info!("[adv] connected");
    Ok(conn)
}

/// Value written to `c`, or the ATT error to reject the write with. The length must match exactly:
/// `[u8; N]` would otherwise accept shorter writes (zero padded).
fn written<T: FromGatt + AsGatt, P: PacketPool>(
    w: &WriteEvent<'_, '_, P>,
    c: &Characteristic<T>,
) -> Result<T, AttErrorCode> {
    let exact = w.with_data(|offset, d| offset == 0 && d.len() == T::MAX_SIZE);
    w.value(c)
        .ok()
        .filter(|_| exact)
        .ok_or(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
}

fn in_range<T: PartialOrd>(range: RangeInclusive<T>) -> impl FnOnce(T) -> Result<T, AttErrorCode> {
    move |v| range.contains(&v).then_some(v).ok_or(AttErrorCode::VALUE_NOT_ALLOWED)
}

/// Handle GATT requests until the central disconnects. Valid writes update `SETTINGS` or `POWER`
/// and are stored by the server (so reads return them); invalid ones are rejected and change
/// nothing. The connection is dropped after `IDLE_DISCONNECT` without writes.
async fn gatt_events<P: PacketPool>(
    server: &Server<'_>,
    gap_name: &Characteristic<Name>,
    conn: &GattConnection<'_, '_, P>,
) {
    let light = &server.light;
    let mut last_write = Instant::now();
    let reason = loop {
        let event = match select(conn.next(), Timer::at(last_write + IDLE_DISCONNECT)).await {
            Either::First(event) => event,
            Either::Second(()) => {
                info!("[gatt] no writes for {} s, disconnecting", IDLE_DISCONNECT.as_secs());
                conn.raw().disconnect();
                last_write = Instant::now(); // ask again later if the link doesn't go down
                continue;
            }
        };
        let reply = match event {
            GattConnectionEvent::Disconnected { reason } => break reason,
            GattConnectionEvent::Gatt { event: GattEvent::Write(w) } => {
                last_write = Instant::now();
                let h = w.handle();
                let result = if h == light.mode.handle {
                    written(&w, &light.mode)
                        .and_then(|m| Mode::from_byte(m).ok_or(AttErrorCode::VALUE_NOT_ALLOWED))
                        .map(|m| update_settings(|s| s.mode = m))
                } else if h == light.color.handle {
                    written(&w, &light.color).map(|c| update_settings(|s| s.color = rgb8(c)))
                } else if h == light.brightness.handle {
                    written(&w, &light.brightness)
                        .and_then(in_range(BRIGHTNESS_RANGE))
                        .map(|v| update_settings(|s| s.brightness = v))
                } else if h == light.rainbow_speed.handle {
                    written(&w, &light.rainbow_speed)
                        .and_then(in_range(SPEED_RANGE))
                        .map(|v| update_settings(|s| s.rainbow_speed = v))
                } else if h == light.rainbow_span.handle {
                    written(&w, &light.rainbow_span)
                        .and_then(in_range(RAINBOW_SPAN_RANGE))
                        .map(|v| update_settings(|s| s.rainbow_span = v))
                } else if h == light.pulse_speed.handle {
                    written(&w, &light.pulse_speed)
                        .and_then(in_range(SPEED_RANGE))
                        .map(|v| update_settings(|s| s.pulse_speed = v))
                } else if h == light.color2.handle {
                    written(&w, &light.color2).map(|c| update_settings(|s| s.color2 = rgb8(c)))
                } else if h == light.fade_speed.handle {
                    written(&w, &light.fade_speed)
                        .and_then(in_range(SPEED_RANGE))
                        .map(|v| update_settings(|s| s.fade_speed = v))
                } else if h == light.twinkle_speed.handle {
                    written(&w, &light.twinkle_speed)
                        .and_then(in_range(SPEED_RANGE))
                        .map(|v| update_settings(|s| s.twinkle_speed = v))
                } else if h == light.power.handle {
                    written(&w, &light.power).and_then(in_range(0..=1)).map(|v| set_power(v == 1))
                } else if h == light.timer.handle {
                    written(&w, &light.timer).map(set_timer)
                } else if h == light.leds.handle {
                    written(&w, &light.leds)
                        .and_then(in_range(LEDS_RANGE))
                        .map(|v| update_settings(|s| s.leds = v))
                } else if h == light.name.handle {
                    // Not with `written`: trouble-host 0.7 panics if a string is too long.
                    w.with_data(|_, d| {
                        if d.len() > NAME_MAX {
                            return Err(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH);
                        }
                        name_bytes(d).ok_or(AttErrorCode::VALUE_NOT_ALLOWED)
                    })
                    .map(|name| {
                        CUSTOM_NAME.lock(|cell| cell.set(name));
                        SETTINGS_CHANGED.signal(());
                        info!("[gatt] name {}", light_name());
                    })
                } else {
                    Ok(()) // not ours: let the server validate it
                };
                match result {
                    Ok(()) => {
                        let reply = w.accept();
                        // After the server has stored it: an empty name reads as the default one.
                        if h == light.name.handle
                            && let Err(e) = publish_name(server, gap_name)
                        {
                            warn!("[gatt] can't publish the name: {e:?}");
                        }
                        reply
                    }
                    Err(code) => {
                        w.with_data(|_, d| warn!("[gatt] rejected write {d:?} to handle {h}: {code:?}"));
                        w.reject(code)
                    }
                }
            }
            GattConnectionEvent::Gatt { event: GattEvent::Read(r) } => {
                // Power and timer change by themselves (the timer counts down and runs out), so
                // the stored values are refreshed before they are read.
                if r.handle() == light.power.handle || r.handle() == light.timer.handle {
                    let now = Instant::now();
                    let p = power(now);
                    let refreshed = server
                        .set(&light.power, &(p.on as u8))
                        .and_then(|()| server.set(&light.timer, &timer_left_secs(p, now)));
                    if let Err(e) = refreshed {
                        warn!("[gatt] can't refresh power state: {e:?}");
                    }
                }
                r.accept()
            }
            GattConnectionEvent::Gatt { event } => event.accept(),
            _ => continue,
        };
        match reply {
            Ok(reply) => reply.send().await,
            Err(e) => warn!("[gatt] error sending response: {e:?}"),
        }
    };
    info!("[gatt] disconnected: {reason:?}");
}

// ---------------------------------------------------------------------------
// LEDs
// ---------------------------------------------------------------------------

/// RMT memory blocks for the LED channel (64 pulses each, 8 in total on the ESP32).
/// Not 8: esp-hal 1.2 sets the refill threshold to `(blocks * 64 / 2) as u8`, which is 0 for 8
/// blocks, so the refill never happens and frames longer than the buffer never end (the first
/// LEDs freeze and the last ones show garbage). 7 blocks = 448 pulses, threshold 224.
const RMT_MEMSIZE: u8 = 7;
/// RMT clock: one tick is 12.5 ns.
const RMT_MHZ: u32 = 80;

/// WS2812B strip on an RMT channel. Not esp-hal-smartled: it always sends its whole buffer, so the
/// number of LEDs would have to be fixed at compile time.
struct LedStrip {
    channel: Channel<'static, Async, Tx>,
    /// One pulse per bit, the reset and the end marker.
    pulses: [PulseCode; LEDS_MAX * 24 + 2],
}

impl LedStrip {
    const ZERO: PulseCode = Self::pulse(Level::High, 400, 800);
    const ONE: PulseCode = Self::pulse(Level::High, 850, 450);
    /// The strip shows the frame after the line is low for this long (300 us).
    const RESET: PulseCode = Self::pulse(Level::Low, 150_000, 150_000);

    const fn pulse(first: Level, first_ns: u32, low_ns: u32) -> PulseCode {
        let first_ticks = (first_ns * RMT_MHZ / 1000) as u16;
        PulseCode::new(first, first_ticks, Level::Low, (low_ns * RMT_MHZ / 1000) as u16)
    }

    /// Send `colors` to the first LEDs of the strip, at most `LEDS_MAX`.
    async fn write(&mut self, colors: &[RGB8]) -> Result<(), esp_hal::rmt::Error> {
        let bits = colors.len() * 24;
        for (pulses, c) in self.pulses.chunks_exact_mut(24).zip(colors) {
            let grb = u32::from_be_bytes([0, c.g, c.r, c.b]);
            for (i, p) in pulses.iter_mut().enumerate() {
                *p = if grb & (1 << (23 - i)) != 0 { Self::ONE } else { Self::ZERO };
            }
        }
        self.pulses[bits] = Self::RESET;
        self.pulses[bits + 1] = PulseCode::end_marker();
        // Exactly the frame: esp-hal reports an error if there is anything after the end marker.
        self.channel.transmit(&self.pulses[..bits + 2]).await
    }
}

// `GAMMA16`: 8-bit input -> 16-bit gamma corrected output, generated by build.rs.
include!(concat!(env!("OUT_DIR"), "/gamma.rs"));

/// Gamma of an 8.8 fixed-point level (0..=255.0), interpolated in `GAMMA16`. Returns 0..=65535.
fn gamma_level(level: u16) -> u32 {
    let i = (level >> 8) as usize;
    let f = (level & 0xff) as u32;
    let a = GAMMA16[i] as u32;
    let b = GAMMA16[(i + 1).min(255)] as u32;
    a + (b - a) * f / 256
}

/// 8.8 fixed-point channels (0..=255.0) before gamma, so slow fades keep sub-step precision.
type Rgb16 = [u16; 3];
/// Light output per channel (gamma applied), 0..=65535. Colors are dimmed and blended in this space.
type Linear = [u16; 3];

/// Full level (255.0) in 8.8 fixed point.
const FULL: u16 = 255 << 8;

fn rgb16(c: RGB8) -> Rgb16 {
    [(c.r as u16) << 8, (c.g as u16) << 8, (c.b as u16) << 8]
}

fn linear(c: Rgb16) -> Linear {
    c.map(|x| gamma_level(x) as u16)
}

/// `c` dimmed to `level` (8.8 fixed point, gamma corrected like a color channel).
fn dim(c: Linear, level: u16) -> Linear {
    let l = gamma_level(level);
    c.map(|x| (x as u32 * l / 65535) as u16)
}

/// `a` blended towards `b` by `t` (65536 = all `b`). Blending linear light keeps the brightness
/// steady; blending before gamma would go dark halfway between two different colors.
fn mix(a: Linear, b: Linear, t: u32) -> Linear {
    // 65535 * 65536 still fits in u32.
    core::array::from_fn(|i| ((a[i] as u32 * (65536 - t) + b[i] as u32 * t) >> 16) as u16)
}

/// Fully saturated, full value color at `hue` (0..=65535 is one turn of the wheel: red, yellow,
/// green, cyan, blue, magenta). Unlike `smart_leds::hsv2rgb` (8-bit hue, 8-bit channels, steps of
/// 6/255), channels change continuously with the hue.
fn rainbow(hue: u16) -> Rgb16 {
    let pos = hue as u32 * 6;
    let up = (((pos & 0xffff) * FULL as u32) >> 16) as u16;
    let down = FULL - up;
    match pos >> 16 {
        0 => [FULL, up, 0],
        1 => [down, FULL, 0],
        2 => [0, FULL, up],
        3 => [0, down, FULL],
        4 => [up, 0, FULL],
        _ => [FULL, 0, down],
    }
}

/// Part of a cycle (2^32 = one cycle) that passes in `elapsed_us`, for a cycle that lasts
/// `period_ms` at 100 % `speed`.
fn cycle_fraction(elapsed_us: u64, period_ms: u64, speed: u16) -> u64 {
    // elapsed_us <= 1 s and speed <= 1000 % keep this below 2^64.
    (elapsed_us.min(1_000_000) << 32) * speed as u64 / (period_ms * 1000 * 100)
}

/// Advance an animation phase (2^32 = one cycle) by `elapsed_us`, for a cycle that lasts
/// `period_ms` at 100 % `speed`. Accumulating the phase, instead of deriving it from the clock,
/// keeps the animation continuous when the speed changes.
fn advance(phase: u32, elapsed_us: u64, period_ms: u64, speed: u16) -> u32 {
    phase.wrapping_add(cycle_fraction(elapsed_us, period_ms, speed) as u32) // whole cycles wrap away
}

/// Triangle wave over one cycle of `phase`: 0, up to 2^31 halfway, back to 0.
fn triangle(phase: u32) -> u32 {
    if phase < 1 << 31 { phase } else { phase.wrapping_neg() }
}

/// Level (8.8 fixed point) going from `min` (0-255) up to full and back down over one cycle.
fn swell(phase: u32, min: u8) -> u16 {
    let min = (min as u64) << 8;
    (min + (((FULL as u64 - min) * triangle(phase) as u64) >> 31)) as u16
}

/// Blend amount of the fade mode at `phase` (0..=65536): from the first color to the second and
/// back, easing in and out so it lingers on each color (smoothstep).
fn fade_amount(phase: u32) -> u32 {
    let t = (triangle(phase) >> 15) as u64; // 0..=65536
    ((t * t * (3 * 65536 - 2 * t)) >> 32) as u32
}

/// `c` dimmed to `level` like a flame: green and blue are dimmed by the square of the level, so
/// dips also turn redder.
fn flame(c: Linear, level: u16) -> Linear {
    let l = gamma_level(level);
    let [r, g, b] = dim(c, level);
    [r, (g as u32 * l / 65535) as u16, (b as u32 * l / 65535) as u16]
}

/// Xorshift PRNG for the candle and twinkle modes, which only need noise.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    fn in_range(&mut self, range: RangeInclusive<u32>) -> u32 {
        let span = (range.end() - range.start()) as u64 + 1;
        range.start() + ((self.next() as u64 * span) >> 32) as u32
    }
}

/// A level (8.8 fixed point) that eases towards a random target, picking a new one every few frames.
#[derive(Clone, Copy)]
struct Flicker {
    level: u16,
    target: u16,
    frames_left: u32,
}

impl Flicker {
    const STEADY: Self = Self { level: FULL, target: FULL, frames_left: 0 };

    /// Advance one frame. A new target is taken from `pick` when the last one has been held for
    /// its random number of frames from `hold`.
    fn step(
        &mut self,
        rng: &mut Rng,
        hold: RangeInclusive<u32>,
        pick: impl FnOnce(&mut Rng) -> u32,
    ) -> u16 {
        if self.frames_left == 0 {
            self.target = pick(rng) as u16;
            self.frames_left = rng.in_range(hold);
        }
        self.frames_left = self.frames_left.saturating_sub(1);
        // Move 1/8 of the way each frame (~40 ms time constant): smooth, but still a flicker.
        let diff = self.target as i32 - self.level as i32;
        self.level = (self.level as i32 + diff / 8) as u16;
        self.level
    }
}

/// 8.8 fixed-point level of a 0-255 value.
fn level(v: u8) -> u32 {
    (v as u32) << 8
}

/// Output level (8.8 fixed point) for the power state at `now`: full while on, 0 while off, and
/// going down to 0 over the last `TIMER_FADE_MS` of the sleep timer.
fn power_target(p: Power, now: Instant) -> u16 {
    match p {
        Power { on: false, .. } => 0,
        Power { off_at: None, .. } => FULL,
        Power { off_at: Some(t), .. } => {
            let left_ms = t.saturating_duration_since(now).as_millis().min(TIMER_FADE_MS);
            (FULL as u64 * left_ms / TIMER_FADE_MS) as u16
        }
    }
}

/// `level` moved towards `target` by at most the part of a `POWER_FADE_MS` fade that passes in
/// `elapsed_us`. Both are 8.8 fixed-point levels.
fn ease(level: u16, target: u16, elapsed_us: u64) -> u16 {
    let step = (FULL as u64 * elapsed_us / (POWER_FADE_MS * 1000)).min(FULL as u64) as u16;
    if target > level { level + step.min(target - level) } else { level - step.min(level - target) }
}

/// Turn the colors into the bytes sent to the LEDs.
///
/// The brightness `scale` (1/65536 of full output) is applied with 8 fractional bits; the
/// fraction is then spread over successive frames (temporal dithering, `dither` keeps the
/// per-channel error). Without this, low brightness leaves only ~16 levels per channel and fades
/// visibly step.
fn render(base: &[Linear], scale: u32, dither: &mut [[u8; 3]], out: &mut [RGB8]) {
    let channel = |x: u16, acc: &mut u8| -> u8 {
        // 8.8 fixed point output value; 65535 * 65536 still fits in u32.
        let v = x as u32 * scale / 65536;
        let sum = *acc as u32 + (v & 0xff);
        *acc = (sum & 0xff) as u8;
        ((v >> 8) + (sum >> 8)) as u8
    };
    for ((o, c), acc) in out.iter_mut().zip(base).zip(dither.iter_mut()) {
        let [ar, ag, ab] = acc;
        *o = RGB8::new(channel(c[0], ar), channel(c[1], ag), channel(c[2], ab));
    }
}

#[embassy_executor::task]
async fn led_task(rmt: RMT<'static>, pin: GPIO33<'static>) {
    // Created here because async drivers can't be sent to another executor.
    let rmt = Rmt::new(rmt, Rate::from_mhz(RMT_MHZ)).expect("RMT init").into_async();
    // The RMT is refilled from this task, not the interrupt. With 1 block (64 pulses, ~2.7 LEDs)
    // the task must refill every ~40 us. With `RMT_MEMSIZE` blocks there is one refill for every
    // ~9 LEDs after the first 18, with ~280 us to do it.
    let config = TxChannelConfig::default()
        .with_clk_divider(1)
        .with_idle_output_level(Level::Low)
        .with_idle_output(true)
        .with_carrier_modulation(false)
        .with_memsize(RMT_MEMSIZE);
    let channel = rmt.channel0.configure_tx(&config).expect("RMT channel init").with_pin(pin);
    let mut led_strip =
        LedStrip { channel, pulses: [PulseCode::end_marker(); LEDS_MAX * 24 + 2] };

    // State of every LED supported; each frame uses the first `leds`.
    let mut all_base = [Linear::default(); LEDS_MAX];
    // Start each LED at a different dither phase so leftover blips don't hit all LEDs together
    // (steps of 0.62 = golden ratio: well spread for any number of LEDs).
    let mut dither = [[0u8; 3]; LEDS_MAX];
    for (i, acc) in dither.iter_mut().enumerate() {
        *acc = [(i * 158) as u8; 3];
    }
    // LEDs that may be lit. When the number of LEDs goes down, the ones left out get a dark frame.
    // All at boot: they keep their colors if only the ESP32 was reset.
    let mut lit = LEDS_MAX;

    // Animation state only advances while its mode is shown, so switching back resumes.
    let mut rainbow_phase = 0u32;
    let mut pulse_phase = 0u32;
    let mut fade_phase = 0u32;
    let mut flame_flicker = Flicker::STEADY;
    let mut led_flicker = [Flicker::STEADY; LEDS_MAX];
    // Phase of each LED's twinkle, `None` while it waits for the next one.
    let mut stars = [None::<u32>; LEDS_MAX];
    let mut rng = Rng(0x9e37_79b9);
    // Output level (8.8 fixed point), eased towards what the power state asks for so the light
    // fades when turned on or off. Starts dark: the light also fades in at boot.
    let mut output = 0u16;
    let mut last = Instant::now();
    let mut ticker = Ticker::every(Duration::from_millis(FRAME_MS));

    loop {
        let s = SETTINGS.lock(Cell::get);
        let leds = s.leds as usize;
        let base = &mut all_base[..leds];
        let now = Instant::now();
        let elapsed_us = (now - last).as_micros();
        last = now;
        output = ease(output, power_target(power(now), now), elapsed_us);
        let color = linear(rgb16(s.color));

        match s.mode {
            Mode::Fixed => base.fill(color),
            Mode::Pulsating => {
                pulse_phase = advance(pulse_phase, elapsed_us, PULSE_PERIOD_MS, s.pulse_speed);
                base.fill(dim(color, swell(pulse_phase, PULSE_MIN)));
            }
            Mode::Rainbow => {
                rainbow_phase =
                    advance(rainbow_phase, elapsed_us, RAINBOW_PERIOD_MS, s.rainbow_speed);
                let hue = (rainbow_phase >> 16) as u16;
                // Hue spread over the strip, 65536 = whole wheel.
                let span = s.rainbow_span as u32 * 65536 / 360;
                for (i, led) in base.iter_mut().enumerate() {
                    let offset = (span * i as u32 / leds as u32) as u16;
                    *led = linear(rainbow(hue.wrapping_add(offset)));
                }
            }
            Mode::Fade => {
                fade_phase = advance(fade_phase, elapsed_us, FADE_PERIOD_MS, s.fade_speed);
                let color2 = linear(rgb16(s.color2));
                base.fill(mix(color, color2, fade_amount(fade_phase)));
            }
            Mode::Candle => {
                // One flame for the whole figure, plus a small flicker of its own on each LED.
                let flame_level = flame_flicker.step(&mut rng, CANDLE_FLAME_HOLD, |rng| {
                    if rng.next() % CANDLE_DIP_ONE_IN == 0 {
                        rng.in_range(level(CANDLE_DIP_MIN)..=level(CANDLE_CALM_MIN))
                    } else {
                        rng.in_range(level(CANDLE_CALM_MIN)..=level(255))
                    }
                });
                for (led, flicker) in base.iter_mut().zip(&mut led_flicker) {
                    let own = flicker.step(&mut rng, CANDLE_LED_HOLD, |rng| {
                        rng.in_range(level(CANDLE_LED_MIN)..=level(255))
                    });
                    *led = flame(color, (flame_level as u32 * own as u32 / FULL as u32) as u16);
                }
            }
            Mode::Twinkle => {
                // Chance of a waiting LED starting a twinkle this frame, 2^32 = certain.
                let start = cycle_fraction(elapsed_us, TWINKLE_GAP_MS, s.twinkle_speed);
                for (led, star) in base.iter_mut().zip(&mut stars) {
                    *star = match *star {
                        None => ((rng.next() as u64) < start).then_some(0),
                        Some(phase) => {
                            let next = advance(phase, elapsed_us, TWINKLE_MS, s.twinkle_speed);
                            (next >= phase).then_some(next) // wrapped around: done
                        }
                    };
                    let level = star.map_or(level(TWINKLE_MIN) as u16, |p| swell(p, TWINKLE_MIN));
                    *led = dim(color, level);
                }
            }
        }

        // The output level is dimmed like a color channel (gamma), so fades look even.
        let scale = brightness_max_scale(s.leds) * s.brightness as u32 / 100;
        let scale = (scale as u64 * gamma_level(output) as u64 / 65535) as u32;
        let mut frame = [RGB8::default(); LEDS_MAX];
        render(base, scale, &mut dither, &mut frame);
        match led_strip.write(&frame[..leds.max(lit)]).await {
            Ok(()) => lit = leds,
            Err(e) => warn!("[led] write error: {e:?}"),
        }

        if LED_PAUSE.load(Ordering::Relaxed) {
            LED_PAUSED.signal(());
            LED_RESUME.wait().await;
            ticker.reset();
        }
        ticker.next().await;
    }
}
