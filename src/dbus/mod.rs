//! D-Bus Unix socket addresses for connections and bind mounts.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use percent_encoding::percent_decode;
use zbus::address::transport::{Transport, Unix, UnixSocket};
use zbus::connection::Builder;
use zbus::{Address, Connection, Error, Guid, Result};

fn unix_entries(address: &str) -> impl Iterator<Item = (UnixSocket, Option<Guid<'static>>)> + '_ {
    address
        .split(';')
        .filter(|entry| entry.starts_with("unix:"))
        .filter_map(|entry| {
            let address = entry.parse::<Address>().ok()?;
            let Transport::Unix(unix) = address.transport() else {
                return None;
            };
            // zbus parses the options but leaves Unix socket names percent-escaped.
            let decode = |name: &OsStr| percent_decode(name.as_bytes()).collect::<Vec<_>>();
            let socket = match unix.path() {
                UnixSocket::File(path) => {
                    let bytes = decode(path.as_os_str());
                    if bytes.contains(&0) {
                        return None;
                    }
                    UnixSocket::File(OsString::from_vec(bytes).into())
                }
                UnixSocket::Abstract(name) => UnixSocket::Abstract(OsString::from_vec(decode(name))),
                _ => return None,
            };
            Some((socket, address.guid().map(Guid::to_owned)))
        })
}

/// Connects to the first usable Unix socket in a D-Bus address list.
pub async fn connect(address: &str) -> Result<Connection> {
    let mut last_error = None;
    for (socket, guid) in unix_entries(address) {
        let mut address = Address::new(Transport::Unix(Unix::new(socket)));
        if let Some(guid) = guid {
            address = address.set_guid(guid)?;
        }
        match Builder::address(address).build().await {
            Ok(conn) => return Ok(conn),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Address(format!("no usable Unix socket in {address:?}"))))
}

/// The first filesystem socket in a D-Bus address list.
pub fn unix_path(address: &str) -> Option<PathBuf> {
    unix_entries(address).find_map(|(socket, _)| match socket {
        UnixSocket::File(path) => Some(path),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_entries_decode_socket_bytes_and_keep_the_guid() {
        let guid = "0123456789abcdef0123456789abcdef";
        let address = format!(
            "tcp:host=localhost,port=42;unix:dir=/tmp;unix:path=%00not-a-file;\
             unix:abstract=bus%00%FF;unix:guid={guid},path=/tmp/bus%3B%2C%FF;unix:path=/tmp/other"
        );
        let path = PathBuf::from(OsString::from_vec(b"/tmp/bus;,\xff".to_vec()));
        let mut entries = unix_entries(&address);
        assert_eq!(
            entries.next(),
            Some((UnixSocket::Abstract(OsString::from_vec(b"bus\0\xff".to_vec())), None))
        );
        assert_eq!(
            entries.next(),
            Some((
                UnixSocket::File(path.clone()),
                Some(Guid::from_static_str(guid).unwrap())
            ))
        );
        assert_eq!(unix_path(&address), Some(path));
    }
}
