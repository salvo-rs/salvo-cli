use ansi_term::Colour::{self, Blue, Green, Yellow};

pub fn print_logo() {
    let art = r"
  ____    _    _ __     _____
 / ___|  / \  | |\ \   / / _ \
 \___ \ / _ \ | | \ \ / / | | |
  ___) / ___ \| |__\ V /| |_| |
 |____/_/   \_\_____\_/  \___/
";
    let lines = art.lines();
    for line in lines {
        let (part_blue, part_green) = line.split_at(line.len() / 2);
        println!("{}{}", Blue.paint(part_blue), Green.paint(part_green));
    }
    println!(); // a new line
}

pub fn warning<S: AsRef<str>>(msg: S) {
    println!("{}", Yellow.paint(msg.as_ref()));
}
pub fn success<S: AsRef<str>>(msg: S) {
    println!("{}", Blue.paint(msg.as_ref()));
}
pub fn gray<S: AsRef<str>>(msg: S) {
    println!("{}", Colour::RGB(128, 128, 128).paint(msg.as_ref()));
}
