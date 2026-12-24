//! The `skill` tool: load a skill's instructions, or one of its files, when
//! a task calls for it (see [`crate::skills`]).
//!
//! The model is shown only skill names and descriptions each turn; this is
//! how it gets the rest. Loading returns the body of `SKILL.md`, the skill's
//! directory, and a listing of its other files, so it can go on to run a
//! script or open a reference.
//!
//! **It never asks**, like the other read-only tools — and so it must not be
//! a way around the ones that do. A global skill lives outside the project,
//! where `read` needs the user's approval; rather than make every reference
//! file of an installed skill a prompt, the optional `file` argument returns
//! one of the skill's *own* files, confined to the skill's directory
//! (resolved, so neither `..` nor a symlink leads out of it). Nothing else
//! outside the project becomes readable through it.
//!
//! Nor is it a way around a rule that keeps a file from being read: a file
//! of a skill that a deny or an ask rule of `read` names — `SKILL.md`
//! itself, or one asked for with `file` — is not returned, and the error
//! names the rule. An ask rule too: this tool asks nobody.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolSpec};
use crate::permissions::screen::Screen;
use crate::skills::{self, Skill};

/// `skills` without those whose `SKILL.md` — where the description shown
/// of a skill is from — `kept` holds back, each counted for its note.
pub(crate) fn open(skills: Vec<Skill>, kept: Option<&Screen>) -> Vec<Skill> {
    let hidden = |skill: &Skill| kept.is_some_and(|kept| kept.hides_file(&instructions(skill)));
    skills.into_iter().filter(|skill| !hidden(skill)).collect()
}

/// The file a skill's name, description and instructions are in.
fn instructions(skill: &Skill) -> PathBuf {
    skill.dir.join("SKILL.md")
}

/// An error when `kept` holds back the file at `path`, saying by which
/// rule; `named` is how the caller spelled the file.
fn held(kept: Option<&Screen>, path: &Path, named: &str) -> Result<()> {
    match kept.and_then(|kept| kept.refusal(path, "this tool")) {
        Some(why) => bail!("{named} is {why}"),
        None => Ok(()),
    }
}

pub struct SkillTool {
    /// The user-global skill directories, fixed when the tool is built so
    /// tests can point it at temp directories instead of the real home.
    global: Vec<PathBuf>,
}

impl SkillTool {
    pub fn new(global: Vec<PathBuf>) -> Self {
        Self { global }
    }
}

impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    // Only reads.
    fn mutates(&self, _args: &Value) -> bool {
        false
    }

    fn requires_approval(&self, _args: &Value) -> bool {
        // Reads skill directories only; see the module docs.
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: "Load a skill: instructions (often with scripts and reference \
                files) for one kind of task. The skills available are listed in the project \
                context by name and description; call this with a skill's name BEFORE doing a \
                task it covers, then follow what it returns. The result is the skill's \
                instructions, its directory, and a list of its other files. To read one of \
                those files, call again with `file` set to its listed path. With no name, \
                lists every skill."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The skill to load, as listed. Omit to list all skills."
                    },
                    "file": {
                        "type": "string",
                        "description": "Instead of the instructions, return this file of the skill (a path relative to the skill's directory, as listed when it was loaded)."
                    }
                }
            }),
        }
    }

    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String> {
        let found = skills::discover(ctx.project_root, &self.global);
        let kept = super::kept(ctx.project_root);
        let kept = kept.as_deref();
        let Some(name) = args.get("name").and_then(Value::as_str) else {
            if found.skills.is_empty() {
                return Ok("no skills are installed".to_string());
            }
            let list = open(found.skills, kept)
                .iter()
                .map(|s| format!("- {} — {}", s.name, s.description))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(super::with_left_out(list, kept));
        };
        let skill = found
            .skills
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| {
                let names: Vec<&str> = found.skills.iter().map(|s| s.name.as_str()).collect();
                anyhow!(
                    "no skill named {name:?}; available: {}",
                    if names.is_empty() {
                        "(none)".to_string()
                    } else {
                        names.join(", ")
                    }
                )
            })?;

        if let Some(file) = args.get("file").and_then(Value::as_str) {
            held(kept, &skill.dir.join(file), &format!("{file:?}"))?;
            return skill.read(file);
        }
        held(kept, &instructions(skill), &format!("the skill {name:?}"))?;

        let mut out = format!(
            "skill: {}\ndirectory: {}\n",
            skill.name,
            skill.dir.display()
        );
        let (files, truncated) = skill.files();
        if !files.is_empty() {
            out.push_str(&format!(
                "files (read one with {{\"name\": {:?}, \"file\": <path>}}; \
                 run scripts by their path under the directory):\n",
                skill.name
            ));
            for f in &files {
                out.push_str(&format!("  {f}\n"));
            }
            if truncated {
                out.push_str("  … and more\n");
            }
        }
        out.push('\n');
        out.push_str(&skill.body()?);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::testutil::{dirs, skill};
    use crate::tools::FileState;
    use std::path::Path;

    /// Call the tool the way the agent would for a tool that needs no
    /// approval.
    fn call(tool: &SkillTool, root: &Path, args: Value) -> Result<String> {
        let mut fstate = FileState::new();
        let mut ctx = ToolCtx {
            project_root: root,
            fstate: &mut fstate,
            approved: false,
        };
        tool.call(&mut ctx, args)
    }

    #[test]
    fn never_asks() {
        let tool = SkillTool::new(Vec::new());
        let args = json!({"name": "x", "file": "/etc/passwd"});
        assert!(!tool.requires_approval_in(&args, Path::new("/project")));
    }

    #[test]
    fn loads_the_body_with_directory_and_files() {
        let (root, global) = dirs("tool-load");
        let dir = skill(
            &global,
            "pdf",
            "read PDFs",
            "# PDF\n\nRun scripts/extract.py.",
        );
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/extract.py"), "print('hi')").unwrap();
        let tool = SkillTool::new(vec![global]);

        let out = call(&tool, &root, json!({"name": "pdf"})).unwrap();
        assert!(
            out.starts_with(&format!(
                "skill: pdf\ndirectory: {}\nfiles (",
                dir.display()
            )),
            "{out}"
        );
        assert!(out.contains("\n  scripts/extract.py\n"), "{out}");
        assert!(
            out.ends_with("\n\n# PDF\n\nRun scripts/extract.py."),
            "{out}"
        );
        assert!(
            !out.contains("description:"),
            "front matter is not repeated"
        );

        // A global skill's file, without approval — but only its own.
        let file = call(
            &tool,
            &root,
            json!({"name": "pdf", "file": "scripts/extract.py"}),
        );
        assert_eq!(file.unwrap(), "print('hi')");
        let escape = call(
            &tool,
            &root,
            json!({"name": "pdf", "file": "../pdf/../../project"}),
        );
        assert!(escape.is_err());
    }

    /// The tool never asks, and is no way around a rule of `read`: what
    /// such a rule names of a skill's files is not returned.
    #[test]
    fn returns_no_file_read_may_not_open() {
        let (root, global) = dirs("tool-kept");
        let rules = "[permissions]\ndeny = [\"read(.env*)\", \"read(.atelier/skills/vault/**)\"]\n\
                     ask = [\"read(*.pem)\"]\n";
        std::fs::write(root.join("atelier.toml"), rules).unwrap();
        let skills = root.join(".atelier/skills");
        let dir = skill(&skills, "deploy", "ship it", "Run deploy.sh.");
        std::fs::write(dir.join(".env.deploy"), "KEPT-BACK env").unwrap();
        std::fs::write(dir.join("ca.pem"), "KEPT-BACK pem").unwrap();
        std::fs::write(dir.join("deploy.sh"), "echo open").unwrap();
        skill(&skills, "vault", "KEPT-BACK description", "KEPT-BACK body");
        let tool = SkillTool::new(vec![global]);
        let from = format!("(project, {})", root.join("atelier.toml").display());

        // A file of a skill, by any spelling of its path.
        for file in [".env.deploy", "./.env.deploy", "../deploy/.env.deploy"] {
            let err = call(&tool, &root, json!({"name": "deploy", "file": file})).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "{file:?} is left out by the permission rule `read(.env*)` {from}. The user \
                     has ruled it out: do not go after it another way."
                )
            );
        }
        let err = call(&tool, &root, json!({"name": "deploy", "file": "ca.pem"})).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains("`read(*.pem)`") && err.contains("this tool asks nobody"),
            "{err}"
        );
        // The rest of the skill is as ever.
        let file = call(&tool, &root, json!({"name": "deploy", "file": "deploy.sh"}));
        assert_eq!(file.unwrap(), "echo open");
        let body = call(&tool, &root, json!({"name": "deploy"})).unwrap();
        assert!(body.ends_with("Run deploy.sh."), "{body}");

        // A skill whose instructions a rule names: not loaded, not listed.
        let err = call(&tool, &root, json!({"name": "vault"}))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("the skill \"vault\" is left out by the permission rule"),
            "{err}"
        );
        assert!(!err.contains("KEPT-BACK"), "{err}");
        assert_eq!(
            call(&tool, &root, json!({})).unwrap(),
            format!(
                "- deploy — ship it\n[1 path left out by the permission rule \
                 `read(.atelier/skills/vault/**)` {from}. The user has ruled them out: do not \
                 go after them another way.]"
            )
        );
    }

    #[test]
    fn a_skill_with_no_other_files_is_just_its_body() {
        let (root, _) = dirs("tool-bare");
        let dir = skill(&root.join(".atelier/skills"), "tidy", "tidy up", "Do it.");
        let out = call(&SkillTool::new(Vec::new()), &root, json!({"name": "tidy"})).unwrap();
        assert_eq!(
            out,
            format!("skill: tidy\ndirectory: {}\n\nDo it.", dir.display())
        );
    }

    #[test]
    fn lists_skills_and_names_them_when_one_is_unknown() {
        let (root, global) = dirs("tool-list");
        let tool = SkillTool::new(vec![global.clone()]);
        assert_eq!(
            call(&tool, &root, json!({})).unwrap(),
            "no skills are installed"
        );
        let err = call(&tool, &root, json!({"name": "nope"})).unwrap_err();
        assert!(err.to_string().contains("available: (none)"), "{err}");

        skill(&root.join(".agents/skills"), "charts", "draw charts", "x");
        skill(&global, "pdf", "read PDFs", "y");
        assert_eq!(
            call(&tool, &root, Value::Null).unwrap(),
            "- charts — draw charts\n- pdf — read PDFs"
        );
        let err = call(&tool, &root, json!({"name": "nope"})).unwrap_err();
        assert!(err.to_string().contains("available: charts, pdf"), "{err}");
    }
}
