use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};

use crate::parser::ast::{RticTask, SharedResources};
use crate::rticx_functions::get_resource_proxy_lock_fn;
use crate::rticx_traits::MUTEX_TY;
use crate::{AppArgs, CorePassBackend, SubApp};

impl SharedResources {
    pub fn generate_shared_resources_def(&self) -> TokenStream2 {
        let shared_struct = &self.strct;
        let resources_ty = &shared_struct.ident;
        let static_instance_name = &self.name_uppercase();
        let init_flag = utils::get_shared_init_flag_name(self.args.core);

        quote! {
            static mut #static_instance_name: core::mem::MaybeUninit<#resources_ty> = core::mem::MaybeUninit::uninit();
            #[doc(hidden)]
            static mut #init_flag: bool = false;
            #shared_struct
        }
    }

    pub fn init_flag_ident(&self) -> syn::Ident {
        utils::get_shared_init_flag_name(self.args.core)
    }

    pub fn generate_resource_proxies(
        &self,
        implementor: &dyn CorePassBackend,
        app_params: &AppArgs,
        app_info: &SubApp,
    ) -> TokenStream2 {
        let static_mut_shared_resources = self.name_uppercase();
        let shared_resources_ty = &self.strct.ident;
        let core = app_info.core;
        let num_cores = app_params.cores;
        let proxies = self.resources.iter().map(|element| {
            let element_name = &element.ident;
            let element_ty = &element.ty;
            let proxy_name = utils::get_proxy_name(element_name, core, num_cores);
            let mutex_ty = format_ident!("{}", MUTEX_TY);

            // generate the implementation of lock function, using external implementation
            let impl_lock_fn = get_resource_proxy_lock_fn(
                implementor,
                app_params,
                app_info,
                element,
                &static_mut_shared_resources,
                shared_resources_ty,
            );

            quote! {
                // Resource proxy for `#element_name`.
                // Lifetime-bound to `&mut self` of the owning task and `!Send + !Sync`
                // so a task cannot re-entrantly lock the same resource or move a
                // priority-tagged proxy across execution contexts.
                pub struct #proxy_name<'a, const TASK_PRIORITY: u16>(
                    core::marker::PhantomData<(&'a mut (), *const ())>,
                );

                impl<'a, const TASK_PRIORITY: u16> #proxy_name<'a, TASK_PRIORITY> {
                    #[inline(always)]
                    unsafe fn new() -> Self {
                        Self(core::marker::PhantomData)
                    }
                }

                impl<'a, const TASK_PRIORITY: u16> #mutex_ty for #proxy_name<'a, TASK_PRIORITY> {
                    type ResourceType = #element_ty;
                    #impl_lock_fn
                }
            }
        });
        quote! {
            #(#proxies)*
        }
    }

    pub fn generate_shared_for_task(&self, task: &RticTask, num_cores: u32) -> TokenStream2 {
        let task_resources_idents = &task.args.shared;
        if task_resources_idents.is_empty() {
            return quote!();
        }

        let task_ty = task.name();
        let task_static_handle = task.name_uppercase();
        let task_prio = task.args.priority;
        let core = self.args.core;
        let init_flag = self.init_flag_ident();
        let task_shared_resources_struct =
            format_ident!("__{}_shared_resources", task.name_snakecase());

        // generate `field_name : proxy_type<'a, priority>` to populate the struct body
        let field_and_proxytype = task_resources_idents.iter().filter_map(|resource_ident| {
            self.get_field(resource_ident).map(|resource| {
                let ident = &resource.ident;
                let proxy_type = utils::get_proxy_name(ident, core, num_cores);
                quote! {#ident: #proxy_type<'a, #task_prio>}
            })
        });
        let proxy_inits = task_resources_idents.iter().filter_map(|resource_ident| {
            self.get_field(resource_ident).map(|resource| {
                let ident = &resource.ident;
                let proxy_type = utils::get_proxy_name(ident, core, num_cores);
                quote! {#ident: unsafe { #proxy_type::new() }}
            })
        });

        quote! {
            // Shared resources access through shared() API for `#task_ty`
            impl #task_ty {
                #[inline(always)]
                pub fn shared(&mut self) -> #task_shared_resources_struct<'_> {
                    assert!(
                        unsafe { core::ptr::read(core::ptr::addr_of!(#init_flag)) },
                        "shared resources cannot be accessed before `#[init]` completes"
                    );
                    assert!(
                        core::ptr::eq(
                            self as *const Self,
                            core::ptr::addr_of!(#task_static_handle).cast::<Self>(),
                        ),
                        "shared resources can only be accessed from the framework-managed task instance"
                    );
                    unsafe { #task_shared_resources_struct::new() }
                }
            }

            // internal struct for `#task_ty` resource proxies
            pub struct #task_shared_resources_struct<'a> {
                #(pub #field_and_proxytype ,)*
            }

            impl<'a> #task_shared_resources_struct<'a> {
                #[inline(always)]
                unsafe fn new() -> Self {
                    Self {
                        #(#proxy_inits ,)*
                    }
                }
            }

        }
    }
}

pub mod utils {
    use quote::format_ident;

    #[inline(always)]
    pub fn get_proxy_name(ident: &syn::Ident, core: u32, num_cores: u32) -> syn::Ident {
        if num_cores <= 1 {
            format_ident!("__{ident}_mutex")
        } else {
            format_ident!("__core{core}_{ident}_mutex")
        }
    }

    #[inline(always)]
    pub fn get_shared_init_flag_name(core: u32) -> syn::Ident {
        format_ident!("__rticx_core{core}_shared_initialized")
    }
}
