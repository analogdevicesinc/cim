//! `remove:`/`keep:` for the package lists of `os-dependencies.yml` and
//! `python-dependencies.yml`.
//!
//! Every level of an `extends:` chain can have its own dependency files, and
//! they are never merged: each is installed from in full. A derived target
//! therefore could not drop a package of its base. Its `overlay:` key can now
//! name `os_dependencies:` and `python_dependencies:` sections with a
//! `remove:` or `keep:` list of package names, which take those packages out
//! of every file of the levels below, in every profile and distro.
//!
//! The levels are handled base first, like the other sections: the overlay
//! of a level acts on the files of the levels below it, so a level's own
//! file is never affected by its own overlay, only by the overlays above it.

use crate::overlay::deserialize_keep;
use noyalib::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The `remove:`/`keep:` list of one dependency file kind in an `overlay:`
/// key.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct DependenciesOverlay {
    /// Packages of the levels below to drop, by name. A version, an extra or
    /// a marker after the name (`bcrypt==5.0.0`, `pyadi-jif[cplex]`) is
    /// left out when matching.
    #[serde(default)]
    pub remove: Vec<String>,
    /// Keep only these packages of the levels below; every other one is
    /// dropped, so packages the base adds later are not inherited. Can't be
    /// combined with `remove:`.
    #[serde(default, deserialize_with = "deserialize_keep")]
    pub keep: Option<Vec<String>>,
}

/// Which dependency file a package list belongs to, since the name of a
/// package is written differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    Os,
    Python,
}

impl PackageKind {
    fn label(self) -> &'static str {
        match self {
            PackageKind::Os => "os-dependencies package",
            PackageKind::Python => "python-dependencies package",
        }
    }
}

/// One level of a chain: its dependency file, if it has one, and its
/// overlay for this kind of file, if it has one.
#[derive(Debug, Clone, Default)]
pub struct DependencyLevel {
    pub file: Option<Value>,
    pub overlay: Option<DependenciesOverlay>,
}

/// The name of a package as written in a list: without a version
/// constraint, extras or an environment marker. Python names are
/// normalised the way pip compares them (case and `-`/`_`/`.` ignored).
/// Anything that is not a plain package (a `-r` option, a URL, a path) is
/// kept as written.
pub fn package_name(item: &str, kind: PackageKind) -> String {
    let item = item.trim();
    if item.starts_with('-') || item.contains("://") || item.starts_with('.') || item.contains('/')
    {
        return item.to_string();
    }
    let end = match kind {
        PackageKind::Os => item.find(['=', '<', '>', ' ']),
        PackageKind::Python => item.find(['[', '=', '<', '>', '!', '~', ';', '@', ' ', '(', ',']),
    };
    let name = end.map_or(item, |i| &item[..i]);
    match kind {
        PackageKind::Os => name.to_string(),
        PackageKind::Python => {
            let mut normalised = String::new();
            for c in name.chars() {
                if matches!(c, '-' | '_' | '.') {
                    if !normalised.ends_with('-') {
                        normalised.push('-');
                    }
                } else {
                    normalised.push(c.to_ascii_lowercase());
                }
            }
            normalised
        }
    }
}

/// Visit every package list of a dependency file: the `packages:` lists
/// (and the lists nested in them by an alias), and the top-level lists
/// that `os-dependencies.yml` defines with an anchor.
fn visit_lists(value: &mut Value, top: bool, visit: &mut dyn FnMut(&mut Vec<Value>)) {
    let Value::Mapping(map) = value else {
        return;
    };
    for (key, child) in map.iter_mut() {
        match child {
            Value::Sequence(items) if top || key == "packages" => visit(items),
            Value::Mapping(_) => visit_lists(child, false, visit),
            _ => {}
        }
    }
}

/// Run `visit` on a list and, recursively, on the lists nested in it.
fn visit_nested(items: &mut Vec<Value>, visit: &mut dyn FnMut(&mut Vec<Value>)) {
    visit(items);
    for item in items.iter_mut() {
        if let Value::Sequence(inner) = item {
            visit_nested(inner, visit);
        }
    }
}

fn package_names(file: &Value, kind: PackageKind) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut file = file.clone();
    visit_lists(&mut file, true, &mut |items| {
        visit_nested(items, &mut |list| {
            for item in list.iter() {
                if let Value::String(s) = item {
                    names.insert(package_name(s, kind));
                }
            }
        });
    });
    names
}

fn drop_packages(file: &mut Value, drop: &BTreeSet<String>, kind: PackageKind) {
    visit_lists(file, true, &mut |items| {
        visit_nested(items, &mut |list| {
            list.retain(|item| match item {
                Value::String(s) => !drop.contains(&package_name(s, kind)),
                _ => true,
            });
        });
    });
}

/// The packages `overlay` drops of `names`. A name the levels below don't
/// have is an error, so a list can't silently go stale.
fn names_to_drop(
    overlay: &DependenciesOverlay,
    names: &BTreeSet<String>,
    kind: PackageKind,
) -> Result<BTreeSet<String>, String> {
    let normalise =
        |list: &[String]| -> Vec<String> { list.iter().map(|n| package_name(n, kind)).collect() };
    let remove = normalise(&overlay.remove);
    if let Some(missing) = remove.iter().find(|n| !names.contains(*n)) {
        return Err(format!(
            "overlay: cannot remove {} '{}': not found in base",
            kind.label(),
            missing
        ));
    }
    let keep = overlay.keep.as_deref().map(normalise);
    let all: Vec<String> = names.iter().cloned().collect();
    Ok(
        crate::overlay::names_to_remove(kind.label(), &all, &keep, &remove)?
            .into_iter()
            .collect(),
    )
}

/// Apply every level's overlay to the files of the levels below it, base
/// first. The levels are given base first.
pub fn apply_dependency_overlays(
    levels: &mut [DependencyLevel],
    kind: PackageKind,
) -> Result<(), String> {
    for i in 0..levels.len() {
        let Some(overlay) = levels[i].overlay.clone() else {
            continue;
        };
        let mut names = BTreeSet::new();
        for level in &levels[..i] {
            if let Some(file) = &level.file {
                names.extend(package_names(file, kind));
            }
        }
        let drop = names_to_drop(&overlay, &names, kind)?;
        for level in &mut levels[..i] {
            if let Some(file) = level.file.as_mut() {
                drop_packages(file, &drop, kind);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Value {
        noyalib::from_str(text).unwrap()
    }

    fn level(file: Option<&str>, overlay: Option<(&[&str], Option<&[&str]>)>) -> DependencyLevel {
        DependencyLevel {
            file: file.map(parse),
            overlay: overlay.map(|(remove, keep)| DependenciesOverlay {
                remove: remove.iter().map(|s| s.to_string()).collect(),
                keep: keep.map(|k| k.iter().map(|s| s.to_string()).collect()),
            }),
        }
    }

    const BASE: &str = "
profiles:
  dev:
    packages:
      - kconfiglib
      - pyadi-iio
      - bcrypt==5.0.0
  full:
    packages:
      - pyadi-iio
      - pyadi-jif[cplex,draw]
      - Rich
default: full
";

    fn packages(level: &DependencyLevel) -> Vec<String> {
        let mut file = level.file.clone().unwrap();
        let mut found = Vec::new();
        visit_lists(&mut file, true, &mut |items| {
            found.push(items.clone());
        });
        found
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    }

    #[test]
    fn test_package_name_ignores_version_extras_and_case() {
        let py = |s| package_name(s, PackageKind::Python);
        assert_eq!(py("bcrypt==5.0.0"), "bcrypt");
        assert_eq!(py("pyadi-jif[cplex,draw]"), "pyadi-jif");
        assert_eq!(py("pydantic>=2,<2.14"), "pydantic");
        assert_eq!(py("Typing_Extensions"), "typing-extensions");
        assert_eq!(py("pywin32; sys_platform == 'win32'"), "pywin32");
        assert_eq!(py("-r other.txt"), "-r other.txt");
        let os = |s| package_name(s, PackageKind::Os);
        assert_eq!(os("libssl-dev"), "libssl-dev");
        assert_eq!(os("cmake=3.22.1-1"), "cmake");
        assert_eq!(os("g++"), "g++");
    }

    #[test]
    fn test_remove_drops_a_package_from_every_profile_of_the_levels_below() {
        let mut levels = vec![
            level(Some(BASE), None),
            level(
                Some("profiles:\n  own:\n    packages: [pyadi-iio]\n"),
                Some((&["pyadi_iio", "bcrypt"], None)),
            ),
        ];
        apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap();
        assert_eq!(
            packages(&levels[0]),
            ["kconfiglib", "pyadi-jif[cplex,draw]", "Rich"]
        );
        // The level's own file is not touched by its own overlay.
        assert_eq!(packages(&levels[1]), ["pyadi-iio"]);
    }

    #[test]
    fn test_keep_drops_every_other_package_and_ignores_later_ones() {
        let mut levels = vec![
            level(Some(BASE), None),
            level(None, Some((&[], Some(&["kconfiglib", "rich"])))),
        ];
        apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap();
        assert_eq!(packages(&levels[0]), ["kconfiglib", "Rich"]);
    }

    #[test]
    fn test_a_name_missing_from_the_levels_below_is_an_error() {
        let mut levels = vec![
            level(Some(BASE), None),
            level(None, Some((&["nope"], None))),
        ];
        let err = apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap_err();
        assert!(
            err.contains("cannot remove") && err.contains("nope"),
            "{err}"
        );

        let mut levels = vec![
            level(Some(BASE), None),
            level(None, Some((&[], Some(&["nope"])))),
        ];
        let err = apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap_err();
        assert!(err.contains("cannot keep") && err.contains("nope"), "{err}");

        let mut levels = vec![
            level(Some(BASE), None),
            level(None, Some((&["rich"], Some(&["rich"])))),
        ];
        let err = apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap_err();
        assert!(err.contains("either keep: or remove:"), "{err}");
    }

    #[test]
    fn test_overlay_reaches_a_package_of_a_level_two_below() {
        let mut levels = vec![
            level(Some(BASE), None),
            level(Some("profiles:\n  mid:\n    packages: [west]\n"), None),
            level(None, Some((&["west", "kconfiglib"], None))),
        ];
        apply_dependency_overlays(&mut levels, PackageKind::Python).unwrap();
        assert!(!packages(&levels[0]).contains(&"kconfiglib".to_string()));
        assert!(packages(&levels[1]).is_empty());
    }

    #[test]
    fn test_os_lists_defined_by_anchor_and_nested_by_alias_are_filtered_too() {
        let os = "
base: &base
  - curl
  - libssl-dev
ubuntu-22.04:
  packages:
    - *base
    - git
";
        let mut levels = vec![
            level(Some(os), None),
            level(None, Some((&["libssl-dev"], None))),
        ];
        apply_dependency_overlays(&mut levels, PackageKind::Os).unwrap();
        let text = noyalib::to_string(levels[0].file.as_ref().unwrap()).unwrap();
        assert!(!text.contains("libssl-dev"), "{text}");
        assert!(text.contains("curl") && text.contains("git"), "{text}");
    }
}
