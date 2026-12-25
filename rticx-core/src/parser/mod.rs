use std::collections::HashMap;

use proc_macro2::Span;
use syn::{Ident, Item, ItemFn, ItemImpl, ItemStruct, ItemUse, Type, spanned::Spanned};

use ast::*;

use crate::common_internal::rticx_traits::IDLE_TRAIT_TY;

pub mod ast;

#[derive(Debug, Clone)]
pub struct SubApp {
    pub core: u32,
    pub shared: Option<SharedResources>,
    pub init: InitTask,
    pub post_init: Option<PostInitTask>,
    pub idle: Option<IdleTask>,
    pub tasks: Vec<HardwareTask>,
}

#[derive(Debug, Clone)]
pub struct App {
    pub app_name: Ident,
    pub args: AppArgs,
    pub sub_apps: Vec<SubApp>,
    pub user_includes: Vec<ItemUse>,
    pub other_code: Vec<Item>,
}

impl App {
    pub fn parse(args: proc_macro2::TokenStream, module: syn::ItemMod) -> syn::Result<Self> {
        let span = module.span();
        let args = AppArgs::parse(args)?;
        let mut shared_resources = Vec::new();
        let mut inits = Vec::with_capacity(1);
        let mut post_inits = Vec::new();
        // idle tasks are a list because the framework may allow more than one idle task in multicore setups,
        // but it is not decided yet how this will be handled
        let mut idles = Vec::new();
        let mut task_structs = Vec::new();
        let mut candidate_impls: Vec<(String, ItemImpl)> = Vec::new();
        let mut user_includes = Vec::new();
        let mut other_code = Vec::new();
        let app_mod_items = module
            .content
            .ok_or(syn::Error::new(span, "Empty app module."))?
            .1;

        for item in app_mod_items {
            match item {
                Item::Fn(function) => {
                    if let Some(attr_idx) = Self::is_init(&function) {
                        inits.push((function, attr_idx))
                    } else if let Some(attr_idx) = Self::is_post_init(&function) {
                        post_inits.push((function, attr_idx))
                    } else {
                        other_code.push(function.into())
                    }
                }
                Item::Struct(strct) => {
                    if let Some(attr_idx) = Self::is_struct_with_attr(&strct, "task") {
                        task_structs.push((strct, attr_idx))
                    } else if let Some(attr_idx) = Self::is_struct_with_attr(&strct, "shared") {
                        shared_resources.push((strct, attr_idx));
                    } else if let Some(attr_idx) = Self::is_struct_with_attr(&strct, "idle") {
                        idles.push((strct, attr_idx))
                    } else {
                        other_code.push(strct.into())
                    }
                }
                Item::Impl(impl_item) => {
                    if let Some(implementor) = Self::capture_trait_impl(&impl_item) {
                        candidate_impls.push((implementor, impl_item));
                    } else {
                        other_code.push(impl_item.into())
                    }
                }
                Item::Use(use_item) => user_includes.push(use_item),
                _ => other_code.push(item),
            }
        }

        let mut shared = Self::construct_shared_resources(shared_resources, args.cores)?;
        let mut inits = Self::construct_inits(inits, span, args.cores)?;
        let mut post_inits = Self::construct_post_inits(post_inits, args.cores)?;
        let mut idles = Self::construct_idle_tasks(idles, &mut candidate_impls, args.cores)?;
        let mut tasks = Self::construct_rtic_tasks(task_structs, &mut candidate_impls, args.cores)?;

        // Preserve any trait impl blocks not consumed by a `#[task]` or `#[idle]`
        // (e.g. `impl Default`, `impl Drop`, `impl From<T>`, helper traits).
        for (_, impl_item) in candidate_impls {
            other_code.push(impl_item.into());
        }

        // partition into sub_applications
        let mut sub_apps = Vec::with_capacity(args.cores as usize);
        for core in 0..args.cores {
            sub_apps.push(SubApp {
                core,
                shared: shared.remove(&core),
                init: match inits.remove(&core) {
                    Some(init) => init,
                    None => {
                        return Err(syn::Error::new(
                            span,
                            format!("No `#[init]` function was found for core {core}."),
                        ));
                    }
                },
                post_init: post_inits.remove(&core),
                idle: idles.remove(&core),
                tasks: tasks.remove(&core).unwrap_or_default(),
            })
        }

        Ok(Self {
            app_name: module.ident,
            args,
            sub_apps,
            user_includes,
            other_code,
        })
    }

    fn is_init(function: &ItemFn) -> Option<usize> {
        for (i, attr) in function.attrs.iter().enumerate() {
            let path = attr.meta.path();
            // we are looking for a path that has a single segment
            if path.segments.len() == 1 && path.segments[0].ident == "init" {
                return Some(i);
            }
        }
        None
    }

    fn is_post_init(function: &ItemFn) -> Option<usize> {
        for (i, attr) in function.attrs.iter().enumerate() {
            let path = attr.meta.path();
            if path.segments.len() == 1 && path.segments[0].ident == "post_init" {
                return Some(i);
            }
        }
        None
    }

    /// returns the index of the `attr_name` attribute if found in the attribute list of some struct
    fn is_struct_with_attr(strct: &ItemStruct, attr_name: &str) -> Option<usize> {
        for (i, attr) in strct.attrs.iter().enumerate() {
            let path = attr.meta.path();
            if path.segments.len() == 1 && path.segments[0].ident == attr_name {
                return Some(i);
            }
        }
        None
    }

    fn capture_trait_impl(impl_item: &ItemImpl) -> Option<String> {
        if let Some((_, ref path, _)) = impl_item.trait_
            && !path.segments.is_empty()
            && let Type::Path(struct_type) = impl_item.self_ty.as_ref()
        {
            return struct_type
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string());
        }
        None
    }

    /// String of the trait an impl block implements, e.g. `RticTask`.
    fn impl_trait_str(impl_item: &ItemImpl) -> Option<String> {
        impl_item
            .trait_
            .as_ref()
            .and_then(|(_, path, _)| path.segments.last())
            .map(|segment| segment.ident.to_string())
    }

    fn take_matching_impl(
        candidate_impls: &mut Vec<(String, ItemImpl)>,
        implementor: &str,
        trait_name: &str,
    ) -> syn::Result<Option<ItemImpl>> {
        let mut found: Option<ItemImpl> = None;
        let mut i = 0;
        while i < candidate_impls.len() {
            let matches = candidate_impls[i].0 == implementor
                && Self::impl_trait_str(&candidate_impls[i].1).as_deref() == Some(trait_name);
            if matches {
                let (_, impl_item) = candidate_impls.remove(i);
                if let Some(existing) = &found {
                    let mut error = syn::Error::new(
                        impl_item.span(),
                        format!("duplicate `impl {trait_name}` for `{implementor}`"),
                    );
                    error.combine(syn::Error::new(existing.span(), "first impl defined here"));
                    return Err(error);
                }
                found = Some(impl_item);
            } else {
                i += 1;
            }
        }
        Ok(found)
    }

    fn check_core_in_range(kind: &str, name: &Ident, core: u32, cores: u32) -> syn::Result<()> {
        if core >= cores {
            return Err(syn::Error::new(
                name.span(),
                format!(
                    "{kind} `{name}` has `core = {core}`, but the application only has {cores} core(s)."
                ),
            ));
        }
        Ok(())
    }

    fn construct_shared_resources(
        shared_resources: Vec<(ItemStruct, usize)>,
        cores: u32,
    ) -> syn::Result<HashMap<u32, SharedResources>> {
        let mut out = HashMap::new();
        for (mut strct, attr_idx) in shared_resources {
            // remove the #[shared] attribute
            let attr = strct.attrs.remove(attr_idx);
            let args = SharedResourcesArgs::parse(attr.meta)?;
            Self::check_core_in_range("`#[shared]` struct", &strct.ident, args.core, cores)?;
            if out.contains_key(&args.core) {
                return Err(syn::Error::new(
                    strct.ident.span(),
                    format!("multiple `#[shared]` structs for core {}", args.core),
                ));
            }
            let parsed_elements = strct
                .fields
                .iter()
                .map(|f| {
                    let ident = f.ident.clone().ok_or_else(|| {
                        syn::Error::new(
                            f.span(),
                            "`#[shared]` struct must use named fields; tuple structs are not supported.",
                        )
                    })?;
                    Ok(SharedElement {
                        ident,
                        ty: f.ty.clone(),
                        priority: 0,
                    })
                })
                .collect::<syn::Result<_>>()?;
            out.insert(
                args.core,
                SharedResources {
                    args,
                    strct,
                    resources: parsed_elements,
                },
            );
        }
        Ok(out)
    }

    /// links the tasks struct definitions with their implementation part and generates a RticTask struct of it.
    /// The returned tasks are already split between hardware and software tasks
    fn construct_rtic_tasks(
        task_structs: Vec<(ItemStruct, usize)>,
        candidate_impls: &mut Vec<(String, ItemImpl)>,
        cores: u32,
    ) -> syn::Result<HashMap<u32, Vec<RticTask>>> {
        let mut out = HashMap::new();
        for (mut task_struct, attr_idx) in task_structs {
            // parse the task attribute args
            let attr = task_struct.attrs.remove(attr_idx);
            let args = TaskArgs::parse(attr.meta)?;
            Self::check_core_in_range("`#[task]`", &task_struct.ident, args.core, cores)?;

            // find and consume the task struct impl whose trait matches `task_trait`
            let trait_name = args.task_trait.to_string();
            let struct_impl = Self::take_matching_impl(
                candidate_impls,
                &task_struct.ident.to_string(),
                &trait_name,
            )?;

            let tasks = out.entry(args.core).or_insert_with(Vec::new);
            let task = RticTask {
                args,
                task_struct,
                struct_impl,
            };
            tasks.push(task);
        }
        Ok(out)
    }

    fn construct_idle_tasks(
        idles: Vec<(ItemStruct, usize)>,
        candidate_impls: &mut Vec<(String, ItemImpl)>,
        cores: u32,
    ) -> syn::Result<HashMap<u32, IdleTask>> {
        let mut out = HashMap::new();
        for (mut idle_struct, init_attr_idx) in idles {
            // remove the #[idle]
            let attrs = idle_struct.attrs.remove(init_attr_idx);
            let args = TaskArgs::parse_idle(attrs.meta)?;
            Self::check_core_in_range("`#[idle]`", &idle_struct.ident, args.core, cores)?;

            // find and consume the task struct impl whose trait is RticIdleTask
            let struct_impl = Self::take_matching_impl(
                candidate_impls,
                &idle_struct.ident.to_string(),
                IDLE_TRAIT_TY,
            )?;

            let core = args.core;
            if out.contains_key(&core) {
                return Err(syn::Error::new(
                    idle_struct.ident.span(),
                    format!("multiple `#[idle]` structs for core {core}"),
                ));
            }
            let task = IdleTask {
                args,
                task_struct: idle_struct,
                struct_impl,
            };
            out.insert(core, task);
        }
        Ok(out)
    }

    fn construct_inits(
        inits: Vec<(ItemFn, usize)>,
        module_span: Span,
        cores: u32,
    ) -> syn::Result<HashMap<u32, InitTask>> {
        if inits.is_empty() {
            return Err(syn::Error::new(
                module_span,
                "No function with #[init] attribute was found in this module.",
            ));
        }

        let mut out = HashMap::new();
        for (mut init_fn, init_attr_idx) in inits {
            // remove the [#init]
            let attr = init_fn.attrs.remove(init_attr_idx);
            let args = InitTaskArgs::parse(attr.meta)?;
            Self::check_core_in_range("`#[init]` function", &init_fn.sig.ident, args.core, cores)?;
            if out.contains_key(&args.core) {
                return Err(syn::Error::new(
                    init_fn.sig.ident.span(),
                    format!("multiple `#[init]` functions for core {}", args.core),
                ));
            }
            out.insert(
                args.core,
                InitTask {
                    args,
                    ident: init_fn.sig.ident.clone(),
                    body: init_fn,
                },
            );
        }
        Ok(out)
    }

    fn construct_post_inits(
        post_inits: Vec<(ItemFn, usize)>,
        cores: u32,
    ) -> syn::Result<HashMap<u32, PostInitTask>> {
        let mut out = HashMap::new();
        for (mut post_init_fn, init_attr_idx) in post_inits {
            let attr = post_init_fn.attrs.remove(init_attr_idx);
            let args = InitTaskArgs::parse(attr.meta)?;
            Self::check_core_in_range(
                "`#[post_init]` function",
                &post_init_fn.sig.ident,
                args.core,
                cores,
            )?;
            if out.contains_key(&args.core) {
                return Err(syn::Error::new(
                    post_init_fn.sig.ident.span(),
                    format!("multiple `#[post_init]` functions for core {}", args.core),
                ));
            }
            out.insert(
                args.core,
                PostInitTask {
                    args,
                    ident: post_init_fn.sig.ident.clone(),
                    body: post_init_fn,
                },
            );
        }
        Ok(out)
    }
}
