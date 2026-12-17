use std::rc::Rc;

use crate::symlib::Symbol;

pub struct Part {
    pub reference: String,
    pub value: String,
    pub sym: Rc<Symbol>,
    /// Explicit footprint "Lib:Name" (from DSL `fp=` or event); None -> default table.
    pub footprint: Option<String>,
}

pub struct Net {
    pub name: String,
    /// (reference, pin number)
    pub pins: Vec<(String, String)>,
}

pub struct Design {
    pub parts: Vec<Part>,
    pub nets: Vec<Net>,
}

pub struct CheckReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Design {
    pub fn part(&self, reference: &str) -> Option<&Part> {
        self.parts.iter().find(|p| p.reference == reference)
    }

    pub fn net_of_pin(&self, reference: &str, pin: &str) -> Option<&Net> {
        self.nets
            .iter()
            .find(|n| n.pins.iter().any(|(r, p)| r == reference && p == pin))
    }

    pub fn net(&self, name: &str) -> Option<&Net> {
        self.nets.iter().find(|n| n.name == name)
    }

    /// All pins of all parts that are not attached to any net.
    pub fn unconnected_pins(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for part in &self.parts {
            for pin in &part.sym.pins {
                if self.net_of_pin(&part.reference, &pin.num).is_none() {
                    out.push((part.reference.clone(), pin.num.clone()));
                }
            }
        }
        out
    }

    pub fn check(&self) -> CheckReport {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();

        let mut seen_refs = std::collections::HashSet::new();
        for p in &self.parts {
            if !seen_refs.insert(p.reference.as_str()) {
                errors.push(format!("duplicate part reference {}", p.reference));
            }
        }

        let mut pin_owner: std::collections::HashMap<(String, String), String> = std::collections::HashMap::new();
        for net in &self.nets {
            if net.name.is_empty() {
                errors.push("net with empty name".to_string());
            }
            for (r, pin) in &net.pins {
                match self.part(r) {
                    None => errors.push(format!("net {}: unknown part {}", net.name, r)),
                    Some(part) => {
                        if !part.sym.pins.iter().any(|pd| &pd.num == pin) {
                            errors.push(format!("net {}: part {} has no pin {}", net.name, r, pin));
                            continue;
                        }
                        if let Some(prev) = pin_owner.insert((r.clone(), pin.clone()), net.name.clone()) {
                            if prev != net.name {
                                errors.push(format!("pin {}.{} is in two nets: {} and {}", r, pin, prev, net.name));
                            }
                        }
                    }
                }
            }
            if net.pins.len() < 2 {
                warnings.push(format!("net {} has fewer than 2 pins", net.name));
            }
        }

        for (r, p) in self.unconnected_pins() {
            warnings.push(format!("pin {}.{} is not in any net (marked no-connect)", r, p));
        }

        CheckReport { errors, warnings }
    }
}
