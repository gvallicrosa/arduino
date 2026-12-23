# Color changing night light

ESP32 night light with a WS2812B LED strip inside a 3D printed figure, controlled over Bluetooth
Low Energy from a phone. Figure taken from [thingiverse](https://www.thingiverse.com/thing:5220507).

- Firmware in Rust (this folder).
- Web app to control it from a phone or computer: [`web/`](web).
- The original Arduino sketch is kept as an example in [`arduino/`](arduino) (no Bluetooth).

[TOC]

## Hardware

* WS2812B LED strip (5V)
* ESP32 DevKitC v4

### Wiring

The LED strip data line goes to **GPIO33**.

![](wiring.png)

## Firmware

### Toolchain setup

The ESP32 (Xtensa) needs Espressif's Rust toolchain:

```sh
cargo install espup espflash
espup install            # installs the `esp` toolchain and writes ~/export-esp.sh
```

Before building in a new shell, load the environment so the Xtensa linker is on `PATH`:

```sh
. ~/export-esp.sh
```

### Build and flash

Connect the board over USB, then:

```sh
cargo run --release      # build, flash and open the serial monitor
cargo build --release    # build only
```

### Setting up a light

The firmware is the same for every figure. A new light uses 5 LEDs: connect with the
[web app](web), open *Advanced* and set the number of LEDs on the strip (up to 60, `LEDS_MAX`). The
light saves it a couple of seconds later (`SETUP_SAVE_DELAY`).

| Figure   | LEDs |
|----------|-----:|
| Dinosaur |   22 |
| Duck     |   20 |
| Tanjiro  |   18 |
| Banyetes |   16 |

The Bluetooth name can also be set in *Advanced*, to tell several lights apart. Until then it is
`led_light_` and the last 4 digits of the Bluetooth address (e.g. `led_light_6708`). The name is
printed on the serial monitor at boot.

### Tuning

Brightness, animation speeds and rainbow width can be changed over BLE (see below). The constants
at the top of [`src/main.rs`](src/main.rs) set their boot values and limits:

- `PULSE_PERIOD_MS`, `RAINBOW_PERIOD_MS`, `FADE_PERIOD_MS`: duration of one cycle at speed 100 %.
- `RAINBOW_SPAN_DEFAULT`: degrees of the color wheel visible along the strip at boot (90).
- `BRIGHTNESS_DEFAULT`: brightness at boot (25 %).
- `PULSE_MIN`: dimmest level of the pulsating mode.
- `TWINKLE_MIN`, `TWINKLE_MS`, `TWINKLE_GAP_MS`: twinkle background level, length of one twinkle
  and average wait between twinkles of an LED.
- `CANDLE_*`: how deep and how often the candle flickers.
- `TIMER_FADE_MS`: the sleep timer fades the light out over its last minute.
- `POWER_FADE_MS`: turning the light on or off fades over half a second.
- `IDLE_DISCONNECT`: a connection with no writes for this long is dropped (2 min).
- `SAVE_DELAY`: the settings are saved once they haven't changed for this long (1 h).

**Brightness limit.** Brightness is a percentage of the most the power budget allows for the
number of LEDs, so 100 % is safe on every figure. The budget is `LED_BUDGET_MA = 350` (500 mA from
USB minus ~150 mA for the ESP32 with BLE), assuming the worst case of every LED at full white, 60 mA
each. With fewer LEDs the limit is higher: 100 % is 0.27 of full output with 22 LEDs, 0.39 with 15
and all of it with 5. LEDs beyond the number set stay dark, so a number that is too low is safe too.
Raise `LED_BUDGET_MA` if the figure has a stronger supply.

LEDs are refreshed at 200 Hz (`FRAME_MS = 5`) with temporal dithering, like FastLED does: at
low brightness each channel only has a few real levels, so the fraction is spread over successive
frames. Don't raise `FRAME_MS` much, or the dithering becomes visible as flicker.

### Logging

The log level is set at build time by `ESP_LOG` in [`.cargo/config.toml`](.cargo/config.toml)
(default `info`). It accepts per-module filters, for example:

```sh
ESP_LOG="info,trouble_host=warn" cargo run --release
```

## BLE protocol

The device advertises its name, **`led_light_<code>`** until one is set (the last 4 digits of its
Bluetooth address, e.g. `led_light_6708`), and one custom service. Writes with an invalid value are rejected with an ATT error.

Service UUID: `937312e0-2354-11eb-9f10-fbc30a62cf38`

| Characteristic | UUID | Format | Range | Default |
|---|---|---|---|---|
| Mode          | `937312e0-2354-11eb-9f10-fbc30a62cf38` | u8: `0` rainbow, `1` fixed, `2` pulsating, `3` candle, `4` fade, `5` twinkle | 0-5 | `0` |
| Color         | `987312e0-2354-11eb-9f10-fbc30a62cf38` | 3 bytes `R G B` | 0-255 each | `FF 00 00` |
| Second color  | `9e7312e0-2354-11eb-9f10-fbc30a62cf38` | 3 bytes `R G B` | 0-255 each | `00 00 FF` |
| Brightness    | `9a7312e0-2354-11eb-9f10-fbc30a62cf38` | u8, % of the maximum for the number of LEDs | 1-100 | 25 |
| Rainbow speed | `9b7312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, % of normal speed | 10-1000 | 100 |
| Rainbow width | `9c7312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, degrees of the color wheel along the strip (0 = all LEDs the same color) | 0-360 | 90 |
| Pulse speed   | `9d7312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, % of normal speed | 10-1000 | 100 |
| Fade speed    | `9f7312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, % of normal speed | 10-1000 | 100 |
| Twinkle speed | `a07312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, % of normal speed | 10-1000 | 100 |
| Power         | `a17312e0-2354-11eb-9f10-fbc30a62cf38` | u8: `1` on, `0` off | 0-1 | `1` |
| Sleep timer   | `a27312e0-2354-11eb-9f10-fbc30a62cf38` | u16 LE, seconds until the light turns off (0 = no timer) | 0-65535 | 0 |
| Number of LEDs | `a37312e0-2354-11eb-9f10-fbc30a62cf38` | u8 | 1-60 | 5 |
| Name          | `a47312e0-2354-11eb-9f10-fbc30a62cf38` | UTF-8 text, empty = back to the default | 0-22 bytes | `led_light_<code>` |

Modes:

- **Rainbow**: the color wheel slides along the strip (speed, width).
- **Fixed**: Color, steady.
- **Pulsating**: Color, dimming and brightening (speed).
- **Candle**: Color flickering like a flame, a bit redder when it dips. Looks best with a warm
  color such as orange `FF6000`. No speed setting.
- **Fade**: the whole figure fades from Color to Second color and back, lingering on each (speed).
- **Twinkle**: Color, dim, with LEDs flaring up one by one like stars (speed).

- All characteristics are read and write. A write with the wrong length is rejected with
  `Invalid Attribute Value Length`, a value out of range with `Value Not Allowed`.
- u16 values are little-endian: write `C800` for 200, `6801` for 360.
- The service and the Mode characteristic share a UUID. This is kept from the first firmware
  so existing clients keep working.
- **Saved settings.** Once no setting has changed for an hour (`SAVE_DELAY`), the settings are
  saved to flash and used at the next boot; until the first save the light boots with the defaults
  above. Unplugging it sooner loses the changes. Changing the number of LEDs saves everything after
  2 seconds instead. Power and the sleep timer are not saved: the light
  always boots on, with no timer.
- **Name.** It reads as the name in use, and is saved 2 seconds after a change. Scanners see a new
  name once the client disconnects. Control characters and text that is not UTF-8 are rejected.
  Writing it doesn't turn the light on.
- **Power and sleep timer.** Writing a time to Sleep timer turns the light on and off again
  that many seconds later, fading out over the last minute (all of it if shorter). Writing `0`
  cancels it, turning the light off cancels it too, and reading it returns the seconds left
  (rounded up). Writing any other setting (mode, colors, brightness, speeds, width, LEDs) turns the
  light on and leaves the timer running. Power reads `0` once the timer has run out.
- The Color is used by every mode but rainbow; the Second color only by fade.
- Only one central can be connected at a time, so a connection with no writes for 2 minutes
  (`IDLE_DISCONNECT`) is dropped and the light advertises again. A forgotten client, like a
  computer with the web app open, can't lock the phone out.
- Speed changes keep the animation where it is (no jump), and each mode resumes where it left off.
- The BLE address is a static random address derived from the chip MAC, so it stays the same
  across reboots.

### Controlling it from a phone

Use the web app in [`web/`](web) (Chrome on Android, Bluefy on iPhone). For raw testing, a
generic BLE app such as nRF Connect works too:

1. Scan and connect to `led_light_…` (or the name you gave it).
2. Open the service `937312e0-…`.
3. Write `02` to Mode for pulsating, then `00FF00` to Color for green.
4. Write `3C00` (60) to Sleep timer: the light fades out over the next minute and turns off.
   Write `00` to Power to turn it off at once, `01` to turn it back on.

## Implementation notes

- Stack: [esp-hal](https://github.com/esp-rs/esp-hal) 1.2, esp-rtos (scheduler + Embassy executor),
  esp-radio (BLE controller), [trouble-host](https://github.com/embassy-rs/trouble) (BLE host / GATT).
- The WS2812B frames are sent with esp-hal's RMT driver directly. esp-hal-smartled needs the number
  of LEDs at compile time.
- `esp-radio` is pinned to `=1.0.0-beta.1`, the only release compatible with esp-hal 1.2.
  `trouble-host` stays on 0.7 because 0.8 needs a newer `bt-hci` than esp-radio uses.
- **ROM symbol workaround:** the ESP32 BLE blob needs three ROM functions missing from
  `esp-rom-sys` 0.1.5. [`ld/esp32_rom_bt_fix.x`](ld/esp32_rom_bt_fix.x) provides them (addresses from
  ESP-IDF's `esp32.rom.ld`) and [`build.rs`](build.rs) passes it to the linker. Remove both once
  `esp-rom-sys` includes them; the build will fail with `undefined reference to ld_iscan_evt_start_cbk`
  if they are still needed.

### Saved settings

[`src/storage.rs`](src/storage.rs) appends a 32-byte record with a checksum to two flash sectors (8 KB).
The settings use the first two of the NVS partition and the name the next two; this firmware doesn't
use the partition for anything else. A sector is erased
only every 128 saves, and never the one with the latest record, so losing power while saving can't
lose the previous settings. The LED task stops between two frames while flash is written, because
interrupts are off and it could not feed the RMT.

To go back to the defaults, name included, erase them:

```sh
espflash erase-region 0x9000 0x4000
```

## Layout

```
src/main.rs             firmware: setup, BLE GATT server, LED task, saved settings
src/storage.rs          keeps the saved settings in flash
ld/esp32_rom_bt_fix.x   missing ESP32 ROM symbols (see above)
build.rs                adds the linker script above
.cargo/config.toml      target, linker flags, flash runner, log level
web/                    Web Bluetooth control app (static page)
arduino/                original Arduino sketch, kept as an example
wiring.png, wiring.fzz  wiring diagram (Fritzing)
```

## Arduino example

[`arduino/arduino.ino`](arduino/arduino.ino) is the original FastLED sketch: a rainbow animation
with no Bluetooth control. Set the number of LEDs (`NUM_LEDS`) and `BRIGHTNESS` for the figure in
the sketch before uploading.

Compile and upload with the `DOIT ESP32 DEVKIT V1` board.

### Install ESP32 support for Arduino IDE

Source [link](https://randomnerdtutorials.com/installing-esp32-arduino-ide-2-0/)

Go to `File > Preferences` and add the following to `Additional Boards Manager URLs` (several urls can be separated by commas):

```plain
https://dl.espressif.com/dl/package_esp32_index.json
```

Open `Tools > Board > Boards Manager` and search and install:

* esp32 by Espressif Systems (1.0.6 on 18/02/2023).

Also install the following packages:

```bash
sudo apt install python3-serial python-is-python3
```

Finally, in the Arduino libraries install:

* FastLED by Daniel Garcia (3.5.0 on 18/02/2023)
