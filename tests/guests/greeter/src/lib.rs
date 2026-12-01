//! Guest side of tests/wit/greeter.wit, written with wit-bindgen: an
//! independent canonical-ABI implementation to test `bindgen!` against.
wit_bindgen::generate!({ path: "../../wit/greeter.wit", world: "greeter" });

use exports::my::greeter::api::{Guest, Mood, Perms, Person, Shape};
use my::greeter::host;

struct Component;

impl Guest for Component {
    fn greet(p: Person) -> String {
        host::log(&format!("greeting {}", p.name));
        format!("Hello, {} ({}) [{}]", p.name, p.age, p.tags.join(", "))
    }

    fn classify(age: u32) -> Mood {
        match age {
            0..=17 => Mood::Happy,
            18..=64 => Mood::Meh,
            _ => Mood::Sad,
        }
    }

    fn area(s: Shape) -> f64 {
        match s {
            Shape::Circle(r) => std::f64::consts::PI * r * r,
            Shape::Rect((w, h)) => w * h,
            Shape::Dot => 0.0,
        }
    }

    fn oldest(people: Vec<Person>) -> Option<Person> {
        people.into_iter().max_by_key(|p| p.age)
    }

    fn find(name: String) -> Result<Person, String> {
        let mut p = host::lookup(&name)?;
        p.tags.push("found".into());
        Ok(p)
    }

    fn grant(name: String, extra: Perms) -> Perms {
        (host::allowed(&name) | extra) - Perms::EXEC
    }
}

export!(Component);
