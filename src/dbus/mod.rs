//! D-Bus Unix socket addresses for connections and bind mounts.

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use zbus::address::transport::{Transport, UnixSocket};
use zbus::connection::Builder;
use zbus::{Address, Connection, Error, Result};

fn unix_entries(address: &str) -> impl Iterator<Item = Address> + '_ {
    address
        .split(';')
        .filter(|entry| entry.starts_with("unix:"))
        .filter_map(|entry| entry.parse::<Address>().ok())
        .filter(|entry| {
            let Transport::Unix(unix) = entry.transport() else {
                return false;
            };
            match unix.path() {
                UnixSocket::File(path) => !path.as_os_str().as_bytes().contains(&0),
                UnixSocket::Abstract(_) => true,
                _ => false,
            }
        })
}

/// Connects to the first usable Unix socket in a D-Bus address list.
pub async fn connect(address: &str) -> Result<Connection> {
    let mut last_error = None;
    for address in unix_entries(address) {
        match Builder::address(address).build().await {
            Ok(conn) => return Ok(conn),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Address(format!("no usable Unix socket in {address:?}"))))
}

/// The first filesystem socket in a D-Bus address list.
pub fn unix_path(address: &str) -> Option<PathBuf> {
    unix_entries(address).find_map(|entry| {
        if let Transport::Unix(unix) = entry.transport()
            && let UnixSocket::File(path) = unix.path()
        {
            Some(path.clone())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use zbus::address::transport::Unix;

    use super::*;

    #[test]
    fn unix_entries_decode_socket_bytes_and_keep_the_guid() {
        let guid = "0123456789abcdef0123456789abcdef";
        let address = format!(
            "tcp:host=localhost,port=42;unix:dir=/tmp;unix:path=%00not-a-file;\
             unix:abstract=bus%2541%00%FF;unix:guid={guid},path=/tmp/bus%2541%3B%2C%FF;unix:path=/tmp/other"
        );
        let path = PathBuf::from(OsString::from_vec(b"/tmp/bus%41;,\xff".to_vec()));
        let mut entries = unix_entries(&address);
        let name = OsString::from_vec(b"bus%41\0\xff".to_vec());
        assert_eq!(
            entries.next(),
            Some(Address::new(Transport::Unix(Unix::new(UnixSocket::Abstract(name)))))
        );
        assert_eq!(entries.next().unwrap().guid().unwrap().as_str(), guid);
        assert_eq!(unix_path(&address), Some(path));
    }
}
