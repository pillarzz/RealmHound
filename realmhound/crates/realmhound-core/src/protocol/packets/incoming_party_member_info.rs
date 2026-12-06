//! IncomingPartyMemberInfoPacket implementation.

use super::traits::RotmgPacket;
use super::PacketReader;
use crate::protocol::data::PartyPlayerData;
use std::io;

/// IncomingPartyMemberInfoPacket (ID 210) - Incoming
#[derive(Debug, Clone)]
pub struct IncomingPartyMemberInfoPacket {
    /// Party ID
    pub party_id: i32,
    /// Player ID of the party leader
    pub leader_id: i16,
    /// Maximum party size
    pub max_size: u8,
    /// List of party members (first member is typically the leader)
    pub party_players: Vec<PartyPlayerData>,
    /// Party description/name set by the party leader
    pub description: String,
    /// Trailing byte appended after the description; meaning unknown.
    pub unknown_trailing: Option<u8>,
}

impl RotmgPacket for IncomingPartyMemberInfoPacket {
    fn deserialize(reader: &mut PacketReader) -> io::Result<Self> {
        let party_id = reader.read_i32()?;
        let leader_id = reader.read_i16()?;
        let max_size = reader.read_byte()?;

        // Read party players array
        let players_len = reader.read_i16()?;
        if players_len < 0 || players_len > 200 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid party players count: {}", players_len),
            ));
        }
        let players_len = players_len as usize;
        let mut party_players = Vec::with_capacity(players_len);
        for _ in 0..players_len {
            party_players.push(PartyPlayerData::deserialize(reader)?);
        }

        let description = reader.read_string()?;
        // Only consume a lone trailing byte; anything more is an unknown layout change.
        let unknown_trailing = if reader.remaining() == 1 {
            Some(reader.read_byte()?)
        } else {
            None
        };

        Ok(Self {
            party_id,
            leader_id,
            max_size,
            party_players,
            description,
            unknown_trailing,
        })
    }

    fn description(&self) -> String {
        format!(
            "PartyMemberInfo: {} players in '{}' (id={})",
            self.party_players.len(),
            self.description,
            self.party_id
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_reads_trailing_byte() {
        for trailing in [0u8, 1u8] {
            // party_id=1, max_size=6, no players, empty description.
            let data = [
                0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, trailing,
            ];
            let mut reader = PacketReader::new(&data);
            let packet = IncomingPartyMemberInfoPacket::deserialize(&mut reader).unwrap();
            assert_eq!(packet.party_id, 1);
            assert_eq!(packet.max_size, 6);
            assert!(packet.party_players.is_empty());
            assert!(packet.description.is_empty());
            assert_eq!(packet.unknown_trailing, Some(trailing));
            assert!(reader.is_fully_parsed());
        }
    }
}
