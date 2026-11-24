use qrcode::{EcLevel, QrCode};

/// QR representation of a LAN invitation for both the command line and TUI.
pub struct PairingQr(QrCode);

impl PairingQr {
    pub fn new(invitation: &str) -> Option<Self> {
        QrCode::with_error_correction_level(invitation, EcLevel::L)
            .ok()
            .map(Self)
    }

    pub fn rows(&self, columns: usize) -> Option<Vec<String>> {
        const QUIET_ZONE: usize = 4;
        const BLOCKS: [char; 16] = [
            ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
        ];
        let code = &self.0;
        let width = code.width() + 2 * QUIET_ZONE;
        // At one module per column the cells look square. Pack two on narrow terminals.
        let step = if width <= columns { 1 } else { 2 };
        if width.div_ceil(step) > columns {
            return None;
        }
        let dark = |x: usize, y: usize| {
            let x = x.wrapping_sub(QUIET_ZONE);
            let y = y.wrapping_sub(QUIET_ZONE);
            usize::from(x < code.width() && y < code.width() && code[(x, y)] == qrcode::Color::Dark)
        };
        let rows = (0..width)
            .step_by(2)
            .map(|y| {
                (0..width)
                    .step_by(step)
                    .map(|x| {
                        let right = x + step - 1;
                        let mask = dark(x, y)
                            | (dark(right, y) << 1)
                            | (dark(x, y + 1) << 2)
                            | (dark(right, y + 1) << 3);
                        BLOCKS[mask]
                    })
                    .collect()
            })
            .collect();
        Some(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_pairing_link_qr_fits_in_a_standard_terminal() {
        for address in [
            "192.168.222.111:65535",
            "FD00:ABCD:ABCD:ABCD:ABCD:ABCD:ABCD:ABCD:65535",
        ] {
            let text = format!("VANORA-LAN:{address}:ABCDEFGHIJKLMNOPQRST");
            let qr = PairingQr::new(&text).unwrap();
            assert!(qr.rows(80).unwrap().len() <= 24 - 5);
        }
    }
}
