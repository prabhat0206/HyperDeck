#![cfg(target_os = "macos")]

use crate::sys_ffi::{
    mach_task_self, IOConnectCallStructMethod, IOObjectRelease, IOServiceClose,
    IOServiceGetMatchingService, IOServiceMatching, IOServiceOpen,
};
use std::ffi::CString;

const STRUCT_SIZE: usize = 80;
const HANDLE_YPC_EVENT: u32 = 2;
const CMD_READ_KEY: u8 = 5;
const CMD_READ_INDEX: u8 = 8;
const CMD_READ_KEY_INFO: u8 = 9;
const FLOAT_TYPE: u32 = 0x666C_7420; // "flt "
const MAX_KEYS: u32 = 4096;

pub struct AppleSmc {
    conn: u32,
    cpu_keys: Vec<u32>,
    gpu_keys: Vec<u32>,
}

impl Drop for AppleSmc {
    fn drop(&mut self) {
        if self.conn != 0 {
            unsafe {
                IOServiceClose(self.conn);
            }
            self.conn = 0;
        }
    }
}

impl AppleSmc {
    pub fn open() -> Option<Self> {
        if !cfg!(target_arch = "aarch64") {
            return None;
        }
        let name = CString::new("AppleSMC").ok()?;
        let service = unsafe { IOServiceGetMatchingService(0, IOServiceMatching(name.as_ptr())) };
        if service == 0 {
            return None;
        }
        let mut conn: u32 = 0;
        let rc = unsafe { IOServiceOpen(service, mach_task_self(), 0, &mut conn) };
        unsafe { IOObjectRelease(service) };
        if rc != 0 || conn == 0 {
            return None;
        }
        let mut smc = Self {
            conn,
            cpu_keys: Vec::new(),
            gpu_keys: Vec::new(),
        };
        if !smc.find_keys() {
            return None;
        }
        Some(smc)
    }

    pub fn read(&self) -> anyhow::Result<(Option<f64>, Option<f64>)> {
        let cpu: Vec<Option<f64>> = self.cpu_keys.iter().map(|&k| self.read_float(k)).collect();
        let gpu: Vec<Option<f64>> = self.gpu_keys.iter().map(|&k| self.read_float(k)).collect();
        if cpu.iter().chain(gpu.iter()).all(|v| v.is_none()) {
            anyhow::bail!("the SMC answered no temperature key");
        }
        Ok((average_temps(&cpu), average_temps(&gpu)))
    }

    pub fn is_cpu_key(key: &str) -> bool {
        let b = key.as_bytes();
        b.len() == 4
            && (key.starts_with("Tp")
                || key.starts_with("Te")
                || (key.starts_with("Ts") && b[3] != b'P'))
    }

    pub fn is_gpu_key(key: &str) -> bool {
        key.len() == 4 && key.starts_with("Tg")
    }

    pub fn average_temps(values: &[Option<f64>]) -> Option<f64> {
        average_temps(values)
    }

    pub fn four_cc(key: &str) -> u32 {
        let b = key.as_bytes();
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }

    pub fn key_name(key: u32) -> String {
        let b = key.to_be_bytes();
        String::from_utf8_lossy(&b).into_owned()
    }

    fn find_keys(&mut self) -> bool {
        let count = self
            .read_raw(Self::four_cc("#KEY"), None)
            .filter(|d| d.len() == 4)
            .map(|d| u32::from_be_bytes([d[0], d[1], d[2], d[3]]))
            .unwrap_or(0);

        for i in 0..count.min(MAX_KEYS) {
            let mut input = [0u8; STRUCT_SIZE];
            input[42] = CMD_READ_INDEX;
            input[44..48].copy_from_slice(&i.to_le_bytes());
            let Some(output) = self.call(&input) else {
                continue;
            };
            let key = u32::from_le_bytes([output[0], output[1], output[2], output[3]]);
            let name = Self::key_name(key);
            let is_cpu = Self::is_cpu_key(&name);
            if !is_cpu && !Self::is_gpu_key(&name) {
                continue;
            }
            if self.read_float(key).is_none() {
                continue;
            }
            if is_cpu {
                self.cpu_keys.push(key);
            } else {
                self.gpu_keys.push(key);
            }
        }
        !self.cpu_keys.is_empty() || !self.gpu_keys.is_empty()
    }

    fn read_float(&self, key: u32) -> Option<f64> {
        let data = self.read_raw(key, Some(FLOAT_TYPE))?;
        if data.len() != 4 {
            return None;
        }
        let f = f32::from_le_bytes([data[0], data[1], data[2], data[3]]) as f64;
        Some(f)
    }

    fn read_raw(&self, key: u32, expected_type: Option<u32>) -> Option<Vec<u8>> {
        let mut input = [0u8; STRUCT_SIZE];
        input[0..4].copy_from_slice(&key.to_le_bytes());
        input[42] = CMD_READ_KEY_INFO;
        let info = self.call(&input)?;
        if info[40] != 0 {
            return None;
        }
        let size = u32::from_le_bytes([info[28], info[29], info[30], info[31]]) as usize;
        let data_type = u32::from_le_bytes([info[32], info[33], info[34], info[35]]);
        if size == 0 || size > 32 || expected_type.is_some_and(|t| t != data_type) {
            return None;
        }

        input[42] = CMD_READ_KEY;
        input[28..32].copy_from_slice(&(size as u32).to_le_bytes());
        let output = self.call(&input)?;
        if output[40] != 0 {
            return None;
        }
        Some(output[48..48 + size].to_vec())
    }

    fn call(&self, input: &[u8; STRUCT_SIZE]) -> Option<[u8; STRUCT_SIZE]> {
        if self.conn == 0 {
            return None;
        }
        let mut output = [0u8; STRUCT_SIZE];
        let mut out_size = STRUCT_SIZE;
        let rc = unsafe {
            IOConnectCallStructMethod(
                self.conn,
                HANDLE_YPC_EVENT,
                input.as_ptr(),
                STRUCT_SIZE,
                output.as_mut_ptr(),
                &mut out_size,
            )
        };
        if rc == 0 {
            Some(output)
        } else {
            None
        }
    }
}

pub fn average_temps(values: &[Option<f64>]) -> Option<f64> {
    let valid: Vec<f64> = values
        .iter()
        .flatten()
        .copied()
        .filter(|&v| v.is_finite() && v > 10.0 && v <= 150.0)
        .collect();
    if valid.is_empty() {
        None
    } else {
        let avg = valid.iter().sum::<f64>() / valid.len() as f64;
        Some((avg * 10.0).round() / 10.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smc_key_classification_and_average() {
        assert!(AppleSmc::is_cpu_key("Tp01"));
        assert!(AppleSmc::is_cpu_key("Te05"));
        assert!(AppleSmc::is_cpu_key("Ts0A"));
        assert!(!AppleSmc::is_cpu_key("Ts0P"));
        assert!(AppleSmc::is_gpu_key("Tg0f"));
        assert!(!AppleSmc::is_gpu_key("Tp01"));
        assert_eq!(
            average_temps(&[Some(0.0), Some(45.25), Some(47.35), None]),
            Some(46.3)
        );
        assert_eq!(average_temps(&[Some(2.0), Some(200.0), None]), None);
    }
}
