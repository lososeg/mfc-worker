use std::{ffi::c_void, mem::size_of, ptr::null_mut, thread, time::Duration};

use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use tokio::sync::watch;

use crate::amd::PciAddress;

type Handle = *mut c_void;
type Allocate = unsafe extern "system" fn(i32) -> *mut c_void;
type Destroy = unsafe extern "C" fn(Handle) -> i32;
type Sample<T> = unsafe extern "C" fn(Handle, i32, *mut T) -> i32;
type IndexedSample<T> = unsafe extern "C" fn(Handle, i32, i32, *mut T) -> i32;
type PciSlot = (u8, u8, u8);

// Sensor indices in the ADL PMLog ABI.
const CORE_CLOCK: usize = 1;
const MEMORY_CLOCK: usize = 2;
const EDGE_TEMPERATURE: usize = 8;
const FAN_RPM: usize = 14;
const GPU_ACTIVITY: usize = 19;
const ASIC_POWER: usize = 23;
const HOTSPOT_TEMPERATURE: usize = 27;

#[derive(Clone, Copy, Default)]
pub(crate) struct Sensors {
    pub(crate) temperature: Option<f64>,
    pub(crate) hotspot: Option<f64>,
    pub(crate) load: Option<i32>,
    pub(crate) core: Option<f64>,
    pub(crate) memory: Option<f64>,
    pub(crate) vram: Option<i32>,
    pub(crate) power: Option<f64>,
    pub(crate) fan: Option<i32>,
}

// ADL 2 uses the Windows AdapterInfo layout, including its Windows-only fields.
#[repr(C)]
struct Adapter {
    size: i32,
    index: i32,
    udid: [u8; 256],
    bus: i32,
    device: i32,
    function: i32,
    vendor: i32,
    name: [u8; 256],
    display: [u8; 256],
    present: i32,
    exists: i32,
    driver_path: [u8; 256],
    driver_path_ext: [u8; 256],
    pnp: [u8; 256],
    display_index: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sensor {
    supported: i32,
    value: i32,
}

#[repr(C)]
struct PmLog {
    size: i32,
    sensors: [Sensor; 256],
}

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

unsafe extern "system" fn allocate(size: i32) -> *mut c_void {
    match usize::try_from(size) {
        Ok(size) => unsafe { malloc(size) },
        Err(_) => null_mut(),
    }
}

struct Adl {
    dll: Library,
    context: Handle,
    destroy: Destroy,
}

impl Adl {
    fn new() -> Option<Self> {
        // Load the installed driver from System32, never from the executable's folder.
        let dll = unsafe { Library::load_with_flags("atiadlxx.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .ok()?;
        let create = symbol::<unsafe extern "C" fn(Allocate, i32, *mut Handle) -> i32>(
            &dll,
            b"ADL2_Main_Control_Create\0",
        )?;
        let destroy = symbol::<Destroy>(&dll, b"ADL2_Main_Control_Destroy\0")?;
        let mut context = null_mut();
        let result = unsafe { create(allocate, 1, &mut context) };
        if result != 0 || context.is_null() {
            return None;
        }
        Some(Self {
            dll,
            context,
            destroy,
        })
    }

    fn adapters(&self) -> Option<Vec<Adapter>> {
        let count = symbol::<unsafe extern "C" fn(Handle, *mut i32) -> i32>(
            &self.dll,
            b"ADL2_Adapter_NumberOfAdapters_Get\0",
        )?;
        let read = symbol::<unsafe extern "C" fn(Handle, *mut Adapter, i32) -> i32>(
            &self.dll,
            b"ADL2_Adapter_AdapterInfo_Get\0",
        )?;
        let mut number = 0;
        if unsafe { count(self.context, &mut number) } != 0 || !(1..=250).contains(&number) {
            return None;
        }
        let mut adapters: Vec<Adapter> = (0..number)
            .map(|_| {
                // The driver requires a size in each entry. All fields are plain integers or bytes.
                let mut adapter: Adapter = unsafe { std::mem::zeroed() };
                adapter.size = size_of::<Adapter>() as i32;
                adapter
            })
            .collect();
        let status = unsafe {
            read(
                self.context,
                adapters.as_mut_ptr(),
                number * size_of::<Adapter>() as i32,
            )
        };
        (status == 0).then_some(adapters)
    }

    fn sample(&self, index: i32) -> Sensors {
        let log = self.read(
            b"ADL2_New_QueryPMLogData_Get\0",
            index,
            PmLog {
                size: size_of::<PmLog>() as i32,
                sensors: [Sensor::default(); 256],
            },
        );
        let metric = |id: usize| {
            log.as_ref().and_then(|log| {
                let sensor = log.sensors[id];
                (sensor.supported != 0).then_some(sensor.value)
            })
        };
        let mut activity = [0_i32; 10];
        activity[0] = size_of::<[i32; 10]>() as i32;
        let activity = if [CORE_CLOCK, MEMORY_CLOCK, GPU_ACTIVITY]
            .iter()
            .any(|&id| metric(id).is_none())
        {
            self.read(b"ADL2_Overdrive5_CurrentActivity_Get\0", index, activity)
        } else {
            None
        };
        let clock = |id, field: usize| {
            metric(id)
                .map(f64::from)
                .or_else(|| activity.map(|activity| f64::from(activity[field]) / 100.0))
        };
        Sensors {
            temperature: metric(EDGE_TEMPERATURE).map(f64::from).or_else(|| {
                self.read_indexed(b"ADL2_Overdrive5_Temperature_Get\0", index, 0, [8, 0])
                    .map(|value| f64::from(value[1]) / 1000.0)
                    .or_else(|| {
                        self.read_indexed(b"ADL2_OverdriveN_Temperature_Get\0", index, 1, 0_i32)
                            .map(|value| f64::from(value) / 1000.0)
                    })
            }),
            hotspot: metric(HOTSPOT_TEMPERATURE).map(f64::from),
            load: metric(GPU_ACTIVITY)
                .or_else(|| activity.map(|activity| activity[4]))
                .filter(|value| (0..=100).contains(value)),
            core: clock(CORE_CLOCK, 1).filter(|&value| value >= 0.0),
            memory: clock(MEMORY_CLOCK, 2).filter(|&value| value >= 0.0),
            vram: self
                .read(b"ADL2_Adapter_VRAMUsage_Get\0", index, 0_i32)
                .filter(|&value| value >= 0),
            power: metric(ASIC_POWER)
                .map(f64::from)
                .or_else(|| {
                    self.read_indexed(b"ADL2_Overdrive6_CurrentPower_Get\0", index, 0, 0_i32)
                        .map(|value| f64::from(value) / 256.0)
                })
                .filter(|&value| value >= 0.0),
            fan: metric(FAN_RPM)
                .or_else(|| {
                    self.read_indexed(b"ADL2_Overdrive5_FanSpeed_Get\0", index, 0, [16, 2, 0, 0])
                        .filter(|value| value[1] == 2)
                        .map(|value| value[2])
                })
                .filter(|&value| value >= 0),
        }
    }

    fn read<T>(&self, name: &[u8], index: i32, mut value: T) -> Option<T> {
        let call = symbol::<Sample<T>>(&self.dll, name)?;
        (unsafe { call(self.context, index, &mut value) } == 0).then_some(value)
    }

    fn read_indexed<T>(&self, name: &[u8], index: i32, sensor: i32, mut value: T) -> Option<T> {
        let call = symbol::<IndexedSample<T>>(&self.dll, name)?;
        (unsafe { call(self.context, index, sensor, &mut value) } == 0).then_some(value)
    }
}

impl Drop for Adl {
    fn drop(&mut self) {
        if !self.context.is_null() {
            unsafe { (self.destroy)(self.context) };
        }
    }
}

fn symbol<T: Copy>(dll: &Library, name: &[u8]) -> Option<T> {
    // Call sites pair each name with its published ADL C signature. The DLL stays loaded in Adl.
    unsafe { dll.get::<T>(name) }.ok().map(|symbol| *symbol)
}

fn adapter_index(adapters: &[Adapter], slot: PciSlot) -> Option<i32> {
    let (bus, device, function) = slot;
    adapters
        .iter()
        .filter(|adapter| matches!(adapter.vendor, 1002 | 0x1002) && adapter.exists != 0)
        .filter(|adapter| {
            (adapter.bus, adapter.device, adapter.function)
                == (bus.into(), device.into(), function.into())
        })
        .max_by_key(|adapter| (adapter.present != 0, std::cmp::Reverse(adapter.index)))
        .map(|adapter| adapter.index)
}

pub(crate) fn monitor(slots: Vec<Option<PciAddress>>) -> watch::Receiver<Vec<Sensors>> {
    let (sender, receiver) = watch::channel(vec![Sensors::default(); slots.len()]);
    thread::spawn(move || {
        while !sender.is_closed() {
            if let Some(adl) = Adl::new() {
                while !sender.is_closed() {
                    let adapters = adl.adapters().unwrap_or_default();
                    let sensors = slots
                        .iter()
                        .map(|slot| {
                            slot.and_then(PciAddress::adl_key)
                                .and_then(|slot| adapter_index(&adapters, slot))
                                .map(|index| adl.sample(index))
                                .unwrap_or_default()
                        })
                        .collect();
                    if sender.send(sensors).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            } else {
                thread::sleep(Duration::from_secs(10));
            }
        }
    });
    receiver
}
