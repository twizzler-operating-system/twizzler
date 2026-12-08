use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use uart_16550::{backend::PioBackend, spec::registers::IER, BaudRate, Config, Uart16550};

use crate::{
    interrupt::{Destination, TriggerMode},
    once::Once,
    panic::is_panicing,
};

type SerialPort = Uart16550<PioBackend>;

/// I/O port base of COM1, used for the kernel console.
const COM1_PORT: u16 = 0x3f8;
/// I/O port base of COM2, used for the debug console. QEMU only provides it
/// when started with `--gdb`.
const COM2_PORT: u16 = 0x2f8;

/// Initializes the serial port at `base`, or returns `None` if no device
/// answers there.
fn init_serial_port(base: u16) -> Option<SerialPort> {
    // SAFETY: `base` is a standard PC COM port, and only this module accesses
    // it.
    let mut serial_port =
        unsafe { Uart16550::new_port(base) }.expect("COM port base should be a valid port range");
    let config = Config {
        baud_rate: BaudRate::Baud115200,
        interrupts: IER::DATA_READY,
        ..Config::DEFAULT
    };
    serial_port.init(config).ok()?;
    Some(serial_port)
}

struct SimpleLock<T> {
    data: UnsafeCell<T>,
    state: AtomicBool,
}

impl<T> SimpleLock<T> {
    fn new(item: T) -> Self {
        Self {
            state: AtomicBool::new(false),
            data: UnsafeCell::new(item),
        }
    }
    fn lock(&self) -> SimpleGuard<'_, T> {
        let int = crate::interrupt::disable();
        if is_panicing() {
            return SimpleGuard { lock: self, int };
        }
        while self
            .state
            .compare_exchange_weak(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            core::hint::spin_loop()
        }
        SimpleGuard { lock: self, int }
    }
}

struct SimpleGuard<'a, T> {
    lock: &'a SimpleLock<T>,
    int: bool,
}

impl<'a, T> Drop for SimpleGuard<'a, T> {
    fn drop(&mut self) {
        self.lock.state.store(false, Ordering::SeqCst);
        crate::interrupt::set(self.int);
    }
}

impl<T> core::ops::Deref for SimpleGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for SimpleGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.data.get() }
    }
}

unsafe impl<T> Send for SimpleLock<T> where T: Send {}
unsafe impl<T> Sync for SimpleLock<T> where T: Send {}
unsafe impl<T> Send for SimpleGuard<'_, T> where T: Send {}
unsafe impl<T> Sync for SimpleGuard<'_, T> where T: Send + Sync {}

static SERIAL1: Once<Option<SimpleLock<SerialPort>>> = Once::new();

fn serial1() -> Option<&'static SimpleLock<SerialPort>> {
    SERIAL1
        .call_once(|| init_serial_port(COM1_PORT).map(SimpleLock::new))
        .as_ref()
}

static SERIAL2: Once<Option<SimpleLock<SerialPort>>> = Once::new();

fn serial2() -> Option<&'static SimpleLock<SerialPort>> {
    SERIAL2
        .call_once(|| init_serial_port(COM2_PORT).map(SimpleLock::new))
        .as_ref()
}

pub fn late_init() {
    crate::arch::set_interrupt(
        36,
        false,
        TriggerMode::Edge,
        crate::interrupt::PinPolarity::ActiveHigh,
        Destination::Bsp,
    );
    crate::arch::set_interrupt(
        35,
        false,
        TriggerMode::Edge,
        crate::interrupt::PinPolarity::ActiveHigh,
        Destination::Bsp,
    );
    interrupt_handler();
}

/// Forwards all received bytes of `serial` to the kernel input.
fn handle_input(serial: Option<&SimpleLock<SerialPort>>, debug: bool) {
    let Some(serial) = serial else {
        return;
    };
    let mut buf = [0; 128];
    // Received data is the only enabled interrupt source. Reading the data
    // acknowledges it.
    let count = serial.lock().receive_bytes(&mut buf);
    for b in &buf[0..count] {
        crate::log::push_input_byte(*b, debug);
    }
}

pub fn interrupt_handler() {
    handle_input(serial1(), false);
    handle_input(serial2(), true);
}

pub fn write(data: &[u8], _flags: crate::log::KernelConsoleWriteFlags, debug: bool) {
    let serial = if debug { serial2() } else { serial1() };
    if let Some(serial) = serial {
        serial.lock().send_bytes_exact(data);
    }
}
