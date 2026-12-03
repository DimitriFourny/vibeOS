//! The shell's variables. Exported ones are mirrored in `vibe_rt::env` (what programs
//! inherit); the rest live only here. The table is shared copy-on-write, so a command
//! substitution saves it for nothing and pays one copy only if it assigns.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;

use vibe_rt::env;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Var {
    pub value: String,
    pub exported: bool,
}

pub type Table = Rc<BTreeMap<String, Var>>;

pub struct Vars {
    t: Table,
}

impl Vars {
    /// The inherited environment, every variable exported.
    pub fn from_env() -> Vars {
        let mut m = BTreeMap::new();
        for (k, v) in env::vars() {
            m.insert(
                k,
                Var {
                    value: v,
                    exported: true,
                },
            );
        }
        Vars { t: Rc::new(m) }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.t.get(name).map(|v| v.value.as_str())
    }

    pub fn var(&self, name: &str) -> Option<&Var> {
        self.t.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Var)> {
        self.t.iter()
    }

    /// `NAME=value`: an exported variable stays exported. Fails for a value the
    /// environment refuses (a NUL byte).
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), ()> {
        let m = Rc::make_mut(&mut self.t);
        match m.get_mut(name) {
            Some(v) => {
                if v.exported {
                    env::set_var(name, value).map_err(|_| ())?;
                }
                v.value.clear();
                v.value.push_str(value);
            }
            None => {
                m.insert(
                    String::from(name),
                    Var {
                        value: String::from(value),
                        exported: false,
                    },
                );
            }
        }
        Ok(())
    }

    /// `export NAME[=value]`. A name with no value that is not set stays unset (there is
    /// nothing to pass on).
    pub fn export(&mut self, name: &str, value: Option<&str>) -> Result<(), ()> {
        let cur = self.t.get(name).map(|v| v.value.clone());
        let Some(v) = value.map(String::from).or(cur) else {
            return Ok(());
        };
        env::set_var(name, &v).map_err(|_| ())?;
        Rc::make_mut(&mut self.t).insert(
            String::from(name),
            Var {
                value: v,
                exported: true,
            },
        );
        Ok(())
    }

    pub fn unset(&mut self, name: &str) {
        if let Some(v) = self.t.get(name) {
            if v.exported {
                env::remove_var(name);
            }
            Rc::make_mut(&mut self.t).remove(name);
        }
    }

    /// Puts a variable back as it was (`None`: unset), for `local` and temporary
    /// assignments.
    pub fn put(&mut self, name: &str, v: Option<Var>) {
        let was_exported = self.t.get(name).is_some_and(|v| v.exported);
        match v {
            Some(v) => {
                if v.exported {
                    let _ = env::set_var(name, &v.value);
                } else if was_exported {
                    env::remove_var(name);
                }
                Rc::make_mut(&mut self.t).insert(String::from(name), v);
            }
            None => self.unset(name),
        }
    }

    pub fn save(&self) -> Table {
        self.t.clone()
    }

    /// Back to a saved table, the environment following.
    pub fn restore(&mut self, saved: Table) {
        if Rc::ptr_eq(&saved, &self.t) {
            return;
        }
        for (k, v) in self.t.iter() {
            if v.exported && !saved.get(k).is_some_and(|s| s.exported) {
                env::remove_var(k);
            }
        }
        for (k, v) in saved.iter() {
            if v.exported && self.t.get(k) != Some(v) {
                let _ = env::set_var(k, &v.value);
            }
        }
        self.t = saved;
    }
}
