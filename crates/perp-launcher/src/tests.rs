use super::*;
use perp_config::apps::App;

struct Place {
    dir: tempfile::TempDir,
    tools: Tools,
    id: Uuid,
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        // Any program will do.
        fs::copy("/usr/bin/true", path("launcher")).unwrap();
        let tools = Tools {
            launcher: path("launcher"),
            command: path("perp"),
            home: None,
            folder: path("Applications/Perpendiculars"),
            announces: false,
        };
        let id = Uuid::new_v4();
        Self { dir, tools, id }
    }

    fn update(&self, name: &str, apps: &[App]) -> io::Result<usize> {
        let machine = Machine {
            id: self.id,
            name,
            apps,
            icons: self.dir.path(),
        };
        update(&self.tools, machine)
    }

    fn files(&self, folder: &str) -> Vec<String> {
        let folder = self.tools.folder.join(folder);
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != RECORD)
            .collect();
        names.sort();
        names
    }
}

fn app(id: &str, name: &str) -> App {
    App {
        id: id.into(),
        name: name.into(),
        icon: None,
    }
}

#[test]
fn makes_an_app_for_each_program_and_keeps_them_up_to_date() {
    let place = Place::new();
    let mut apps = vec![
        app("1", "Notepad"),
        app("2", "NotePad"),
        app("3", "A/B: <C>"),
    ];
    assert_eq!(place.update("Windows", &apps).unwrap(), 3);
    let files = ["A-B- <C>.app", "NotePad 2.app", "Notepad.app"];
    assert_eq!(place.files("Windows"), files);

    let one = place.tools.folder.join("Windows/A-B- <C>.app");
    let check = |arguments: &[&str]| {
        let mut command = Command::new(arguments[0]);
        let output = command.args(&arguments[1..]).arg(&one).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    check(&["/usr/bin/codesign", "--verify", "--strict"]);
    let read = |key: &str| {
        let output = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(one.join("Contents/Info.plist"))
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(read("CFBundleName"), "A-B- <C>");
    let target = fs::read_to_string(one.join("Contents").join(TARGET)).unwrap();
    let command = place.tools.command.display();
    assert_eq!(target, format!("{command}\n{}\n3\n\n", place.id));

    // Nothing to do, then one more, one less, and another name for the VM.
    assert_eq!(place.update("Windows", &apps).unwrap(), 0);
    apps.remove(1);
    apps.push(app("4", "Paint"));
    assert_eq!(place.update("Windows", &apps).unwrap(), 1);
    let files = ["A-B- <C>.app", "Notepad.app", "Paint.app"];
    assert_eq!(place.files("Windows"), files);
    // Only the folder has the name in it.
    assert_eq!(place.update("My Windows", &apps).unwrap(), 0);
    assert_eq!(place.files("My Windows"), files);
    assert!(!place.tools.folder.join("Windows").exists());

    remove(&place.tools, place.id).unwrap();
    assert!(!place.tools.folder.exists());
    remove(&place.tools, place.id).unwrap();
}

#[test]
fn leaves_everything_else_alone() {
    let place = Place::new();
    let folder = place.tools.folder.join("Windows");
    fs::create_dir_all(folder.join("Notepad.app")).unwrap();
    // The folder is somebody else's, so there is another one.
    assert_eq!(place.update("Windows", &[app("1", "Notepad")]).unwrap(), 1);
    let own = format!("Windows ({})", &place.id.simple().to_string()[..8]);
    assert_eq!(place.files(&own), ["Notepad.app"]);
    assert_eq!(place.files("Windows"), ["Notepad.app"]);

    let foreign = place.tools.folder.join(&own).join("Paint.app");
    fs::create_dir(&foreign).unwrap();
    let apps = [app("1", "Notepad"), app("2", "Paint")];
    let error = place.update("Windows", &apps).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    remove(&place.tools, place.id).unwrap();
    assert_eq!(place.files(&own), ["Paint.app"]);
    assert_eq!(place.files("Windows"), ["Notepad.app"]);
}

#[test]
fn refuses_names_that_would_leave_the_folder() {
    for (name, file) in [
        ("../../evil", Some("-..-evil")),
        ("..", None),
        (" . ", None),
        ("a\nb", Some("ab")),
        ("Büro", Some("Büro")),
    ] {
        assert_eq!(file_name(name).as_deref(), file, "{name:?}");
    }
    assert!(file_name(&"ü".repeat(300)).unwrap().len() <= 200);
    let place = Place::new();
    // A program whose ID cannot be written down gets no app.
    assert_eq!(place.update("W", &[app("1\u{1}", "Notepad")]).unwrap(), 0);
}

#[test]
fn icons_open_on_the_mac() {
    let dir = tempfile::tempdir().unwrap();
    let mut picture = Vec::new();
    let mut encoder = png::Encoder::new(&mut picture, 40, 20);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[200; 40 * 20 * 4]).unwrap();
    writer.finish().unwrap();
    for (name, picture) in [
        ("a", Some(&picture[..])),
        ("b", None),
        ("c", Some(&[1, 2, 3][..])),
    ] {
        let file = dir.path().join(format!("{name}.icns"));
        fs::write(&file, icon::draw(picture).unwrap()).unwrap();
        let output = Command::new("/usr/bin/sips")
            .args(["-g", "pixelWidth"])
            .arg(&file)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.contains("pixelWidth: 512"), "{text}");
    }
}
