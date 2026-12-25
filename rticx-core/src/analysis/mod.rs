use std::collections::HashSet;

use syn::Ident;

use crate::App;
use crate::parser::SubApp;
use crate::parser::ast::{HardwareTask, IdleTask, SharedResources};
#[derive(Debug, Clone)]
pub struct Analysis {
    pub sub_analysis: Vec<SubAnalysis>,
    pub task_traits: HashSet<syn::Ident>,
}

impl Analysis {
    /// - updates resource ceilings
    /// - collects and structure key information about the user application to be used during code generation
    /// - collect the task traits
    pub fn run(parsed_app: &mut App) -> syn::Result<Self> {
        // update resource ceilings
        for app in parsed_app.sub_apps.iter_mut() {
            update_resource_priorities(app.core, app.shared.as_mut(), &app.tasks, app.idle.as_ref())?;
        }

        // collect and structure key information about the user application to be used during code generation
        let sub_analysis = parsed_app
            .sub_apps
            .iter()
            .map(SubAnalysis::run)
            .collect::<syn::Result<_>>()?;

        let mut task_traits = HashSet::new();
        for subapp in parsed_app.sub_apps.iter() {
            for task in subapp.tasks.iter() {
                task_traits.insert(task.args.task_trait.clone());
            }
            if let Some(idle) = &subapp.idle {
                task_traits.insert(idle.args.task_trait.clone());
            }
        }

        Ok(Self {
            sub_analysis,
            task_traits,
        })
    }
}

#[derive(Debug, Clone)]
pub struct UsedIrq {
    pub name: Ident,
    pub priority: u16,
}

#[derive(Debug, Clone)]
pub struct SubAnalysis {
    // used interrupts and their priorities
    pub used_irqs: Vec<UsedIrq>,
    // tasks the user must initialize through the `TaskInits` struct returned by `#[init]`
    pub late_resource_tasks: Vec<LateResourceTask>,
}

impl SubAnalysis {
    pub fn run(app: &SubApp) -> syn::Result<Self> {
        // hw interrupts bound to hardware tasks; reject duplicate bindings on the same core
        let mut seen_irqs = HashSet::new();
        let mut used_interrupts = Vec::new();
        for t in &app.tasks {
            if let Some(name) = &t.args.binds {
                if !seen_irqs.insert(name.to_string()) {
                    return Err(syn::Error::new(
                        name.span(),
                        format!(
                            "interrupt `{name}` is bound to multiple tasks on core {}",
                            app.core
                        ),
                    ));
                }
                used_interrupts.push(UsedIrq {
                    name: name.clone(),
                    priority: t.args.priority,
                });
            }
        }

        // All user tasks must be initialized explicitly by the user through the
        // `TaskInits` struct returned by `#[init]`. Only framework-generated
        // tasks (marked with `init = generated`) are constructed by the
        // framework itself.
        let user_initializable_tasks = app
            .tasks
            .iter()
            .chain(app.idle.iter()) // idle is also a task and we shouldn't forget it
            .filter_map(|t| {
                if t.args.init_generated {
                    None
                } else {
                    Some(LateResourceTask {
                        task_name: t.task_struct.ident.clone(),
                    })
                }
            })
            .collect();

        Ok(Self {
            used_irqs: used_interrupts,
            late_resource_tasks: user_initializable_tasks,
        })
    }
}

fn update_resource_priorities(
    core: u32,
    shared: Option<&mut SharedResources>,
    hw_tasks: &[HardwareTask],
    idle: Option<&IdleTask>,
) -> syn::Result<()> {
    let all_tasks = hw_tasks.iter().chain(idle);
    let Some(shared) = shared else {
        for task in all_tasks {
            if let Some(resource_ident) = task.args.shared.first() {
                return Err(syn::Error::new(
                    resource_ident.span(),
                    format!(
                        "the resource `{resource_ident}` was referenced in `shared = [...]`, but no `#[shared]` struct is defined for core {core}"
                    ),
                ));
            }
        }
        return Ok(());
    };
    for task in all_tasks {
        let task_priority = task.args.priority;
        let mut seen_resources = HashSet::new();
        for resource_ident in task.args.shared.iter() {
            if !seen_resources.insert(resource_ident.to_string()) {
                return Err(syn::Error::new(
                    resource_ident.span(),
                    format!(
                        "duplicate shared resource `{resource_ident}` in task `{}`",
                        task.name()
                    ),
                ));
            }
            if let Some(shared_element) = shared.get_field_mut(resource_ident) {
                if shared_element.priority < task_priority {
                    shared_element.priority = task_priority
                }
            } else {
                return Err(syn::Error::new(
                    resource_ident.span(),
                    format!(
                        "the resource `{resource_ident}` was not found in the `#[shared]` struct `{}`",
                        shared.strct.ident
                    ),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LateResourceTask {
    pub task_name: Ident,
}
impl LateResourceTask {
    /// By convention, this method is used to generate the name of the static task instance
    pub fn name_uppercase(&self) -> Ident {
        crate::parser::ast::uppercase_ident(&self.task_name)
    }

    pub fn name_snakecase(&self) -> Ident {
        crate::parser::ast::snakecase_ident(&self.task_name)
    }
}
