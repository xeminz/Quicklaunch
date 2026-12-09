// Signiert Release-Dateien fuer den Update-Check von QuickLaunch.
// Der geheime Schluessel (32 Byte, hex) kommt aus der Umgebungsvariable QL_SIGNING_KEY.
//
//   cargo run --release --example sign -- pubkey          -> oeffentlichen Schluessel ausgeben
//   cargo run --release --example sign -- sign <datei>    -> <datei>.sig schreiben

use ed25519_dalek::ed25519::signature::Signer;
use ed25519_dalek::SigningKey;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let seed_hex = std::env::var("QL_SIGNING_KEY").expect("QL_SIGNING_KEY ist nicht gesetzt");
    // BOM, Zeilenumbrueche und Leerzeichen entfernen (z. B. wenn Windows PowerShell das Secret gesetzt hat)
    let seed_hex: String = seed_hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let seed_hex = seed_hex.as_str();
    assert_eq!(seed_hex.len(), 64, "QL_SIGNING_KEY muss 64 Hex-Zeichen lang sein");
    let mut seed = [0u8; 32];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = u8::from_str_radix(&seed_hex[i * 2..i * 2 + 2], 16).expect("QL_SIGNING_KEY ist kein Hex");
    }
    let key = SigningKey::from_bytes(&seed);
    match args.get(1).map(String::as_str) {
        Some("pubkey") => println!("{}", hex(key.verifying_key().as_bytes())),
        Some("sign") => {
            let file = args.get(2).expect("Datei fehlt");
            let data = std::fs::read(file).expect("Datei nicht lesbar");
            let sig = key.sign(&data);
            std::fs::write(format!("{}.sig", file), hex(&sig.to_bytes())).expect("Signatur nicht schreibbar");
            println!("{}.sig geschrieben", file);
        }
        _ => eprintln!("Benutzung: sign pubkey | sign sign <datei>"),
    }
}
