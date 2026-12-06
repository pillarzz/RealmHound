//! UpgradeEnchanter packet implementation; name and semantics unconfirmed.

use super::traits::RotmgPacket;
use super::PacketReader;
use std::io;

/// UpgradeEnchanter packet (ID 185) - Incoming
#[derive(Debug, Clone)]
pub struct UpgradeEnchanterPacket {
    /// Meaning not yet confirmed.
    pub value: i32,
    pub item_type: i32,
    /// Trailing byte; always 0 so far.
    pub flag: u8,
}

impl RotmgPacket for UpgradeEnchanterPacket {
    fn deserialize(reader: &mut PacketReader) -> io::Result<Self> {
        let value = reader.read_i32()?;
        let item_type = reader.read_i32()?;
        let flag = reader.read_byte()?;
        Ok(Self {
            value,
            item_type,
            flag,
        })
    }

    fn description(&self) -> String {
        format!(
            "UpgradeEnchanter: value={}, item_type={}, flag={}",
            self.value, self.item_type, self.flag
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize() {
        let data = [0x00, 0x00, 0x00, 0x7B, 0x00, 0x00, 0xCE, 0x44, 0x00];
        let mut reader = PacketReader::new(&data);
        let packet = UpgradeEnchanterPacket::deserialize(&mut reader).unwrap();
        assert_eq!(packet.value, 123);
        assert_eq!(packet.item_type, 0xCE44);
        assert_eq!(packet.flag, 0);
        assert!(reader.is_fully_parsed());
    }
}
