use proc_macro2::TokenStream;
use quote::quote;
use rticx_core::analysis::Analysis;
use rticx_core::codegen::CodeGen;
use rticx_core::mock_backend::MockCoreBackend;
use rticx_core::parser::App;

mod common;

// ---------------------------------------------------------------------------
// Expansion tests: run the full `CodeGen::run()` for a whole app and verify
// that the generated TokenStream contains the expected sections. Instead of
// checking raw substrings, each expected section is itself built with
// `quote!{...}` and its `.to_string()` is searched inside the generated
// `.to_string()`.
// ---------------------------------------------------------------------------

/// Asserts that the `expected` tokenstream (rendered to a string) is present
/// as a contiguous substring of the `generated` string. A `label` is used to
/// make failures easier to diagnose.
fn assert_section_present(generated: &str, expected: TokenStream, label: &str) {
    let expected = expected.to_string();
    assert!(
        generated.contains(&expected),
        "missing expected section `{label}` in the generated output\n\
         expected:\n{expected}\n\n\
         generated:\n{generated}"
    );
}

#[test]
fn codegen_writes_generated_task_as_unit_literal() {
    let args = common::single_core_app_args();
    let module: syn::ItemMod = syn::parse_quote! {
        mod app {
            #[shared]
            struct Shared {
                pub counter: u32,
            }

            #[init]
            fn init() -> (Shared, TaskInits) {
                (Shared { counter: 0 }, TaskInits {})
            }

            // framework-generated task: not in TaskInits, written as a literal
            #[task(binds = UART, priority = 2, init = generated)]
            struct GenTask;

            impl RticTask for GenTask {
                fn exec(&mut self) {}
            }
        }
    };
    let mut app = App::parse(args, module).expect("valid app");
    let analysis = Analysis::run(&mut app).expect("analysis succeeds");
    let tokens = CodeGen::new(&MockCoreBackend, &app, &analysis).run();
    let generated = tokens.to_string();

    // empty TaskInits struct (no user tasks on this core)
    assert_section_present(
        &generated,
        quote! { pub struct TaskInits { } },
        "empty TaskInits struct",
    );

    // the generated task is written as a unit literal inside the entry
    assert_section_present(
        &generated,
        quote! {
            unsafe { (* core :: ptr :: addr_of_mut ! (GEN_TASK)) . write (GenTask) ; }
        },
        "generated task literal write",
    );
}

#[test]
fn codegen_expands_single_core_app() {
    let args = common::single_core_app_args();
    let module = common::single_core_app_module();
    let mut app = App::parse(args, module).expect("valid app");
    let analysis = Analysis::run(&mut app).expect("analysis succeeds");
    let tokens = CodeGen::new(&MockCoreBackend, &app, &analysis).run();
    let generated = tokens.to_string();

    // ---- module shell ----
    assert_section_present(&generated, quote! { pub mod app }, "app module declaration");
    assert_section_present(
        &generated,
        quote! { use mypac as _ ; },
        "PAC import statement",
    );

    // ---- rticx traits module ----
    assert_section_present(
        &generated,
        quote! { pub mod rticx_traits },
        "rticx_traits module",
    );
    assert_section_present(&generated, quote! { pub trait RticTask }, "RticTask trait");
    assert_section_present(
        &generated,
        quote! { pub trait RticIdleTask },
        "RticIdleTask trait",
    );
    assert_section_present(
        &generated,
        quote! { pub trait RticMutex },
        "RticMutex trait",
    );
    assert_section_present(
        &generated,
        quote! { pub use rticx_traits :: * ; },
        "rticx_traits re-export",
    );

    // ---- interrupt-free critical section function ----
    assert_section_present(
        &generated,
        quote! { pub fn __rticx_interrupt_free < F , R > (f : F) -> R where F : FnOnce () -> R },
        "interrupt-free function signature",
    );

    // ---- shared resources definition for core 0 ----
    assert_section_present(
        &generated,
        quote! {
            static mut SHARED : core :: mem :: MaybeUninit < Shared > = core :: mem :: MaybeUninit :: uninit () ;
            # [doc (hidden)]
            static mut __rticx_core0_shared_initialized : bool = false ;
            struct Shared { pub counter : u32 , }
        },
        "shared resources definition",
    );

    // ---- task definition for `UartTask` ----
    assert_section_present(
        &generated,
        quote! {
            static mut UART_TASK : core :: mem :: MaybeUninit < UartTask > = core :: mem :: MaybeUninit :: uninit () ;
            struct UartTask ;
        },
        "task static + struct",
    );
    assert_section_present(
        &generated,
        quote! { const _ : fn () = || { __rticx_trait_checks :: implements_rtic_task :: < UartTask > () ; } ; },
        "task trait check",
    );
    assert_section_present(
        &generated,
        quote! { impl UartTask { pub const fn priority () -> u16 { 2u16 } } },
        "task priority function",
    );

    // ---- shared-resources access struct for `UartTask` ----
    assert_section_present(
        &generated,
        quote! {
            impl UartTask {
                # [inline (always)]
                pub fn shared (& mut self) -> __uart_task_shared_resources < '_ > {
                    assert ! (
                        unsafe { core :: ptr :: read (core :: ptr :: addr_of ! (__rticx_core0_shared_initialized)) } ,
                        "shared resources cannot be accessed before `#[init]` completes"
                    ) ;
                    assert ! (
                        core :: ptr :: eq (
                            self as * const Self ,
                            core :: ptr :: addr_of ! (UART_TASK) . cast :: < Self > () ,
                        ) ,
                        "shared resources can only be accessed from the framework-managed task instance"
                    ) ;
                    unsafe { __uart_task_shared_resources :: new () }
                }
            }
        },
        "task shared() accessor",
    );
    assert_section_present(
        &generated,
        quote! {
            pub struct __uart_task_shared_resources < 'a > {
                pub counter : __counter_mutex < 'a , 2u16 > ,
            }
        },
        "task shared resources struct",
    );

    // ---- resource proxy for `counter` ----
    assert_section_present(
        &generated,
        quote! {
            pub struct __counter_mutex < 'a , const TASK_PRIORITY : u16 > (
                core :: marker :: PhantomData < (& 'a mut () , * const ()) > ,
            ) ;
        },
        "resource proxy struct",
    );
    assert_section_present(
        &generated,
        quote! {
            impl < 'a , const TASK_PRIORITY : u16 > RticMutex for __counter_mutex < 'a , TASK_PRIORITY > {
                type ResourceType = u32 ;
                fn lock < R > (& mut self , f : impl FnOnce (& mut Self :: ResourceType) -> R) -> R {
                    f (unsafe { & mut * resource_ptr })
                }
            }
        },
        "mutex impl for proxy",
    );
    assert_section_present(
        &generated,
        quote! {
            impl < 'a , const TASK_PRIORITY : u16 > __counter_mutex < 'a , TASK_PRIORITY > {
                # [inline (always)]
                unsafe fn new () -> Self { Self (core :: marker :: PhantomData) }
            }
        },
        "resource proxy constructor",
    );

    // ---- hardware-task to interrupt binding ----
    assert_section_present(
        &generated,
        quote! {
            # [allow (non_snake_case)]
            # [unsafe (no_mangle)]
            unsafe extern "C" fn UART () {
                unsafe { (* core :: ptr :: addr_of_mut ! (UART_TASK)) . assume_init_mut () . exec () } ;
            }
        },
        "hw task to irq binding",
    );

    // ---- TaskInits struct ----
    assert_section_present(
        &generated,
        quote! {
            pub struct TaskInits {
                pub uart_task : UartTask ,
                pub idle : Idle ,
            }
        },
        "TaskInits struct",
    );

    // ---- entry point ----
    assert_section_present(
        &generated,
        quote! {
            # [unsafe (no_mangle)]
            fn main () -> ! {
                __rticx_interrupt_free (|| {
                    let (__shared_resources , __task_inits) : (Shared , TaskInits) = init () ;
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (SHARED)) . write (__shared_resources) ;
                        core :: ptr :: write (core :: ptr :: addr_of_mut ! (__rticx_core0_shared_initialized) , true) ;
                    }
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (UART_TASK)) . write (__task_inits . uart_task) ;
                        (* core :: ptr :: addr_of_mut ! (IDLE)) . write (__task_inits . idle) ;
                    }
                }) ;
                unsafe {
                    (* core :: ptr :: addr_of_mut ! (IDLE)) . assume_init_mut () . exec () ;
                }
            }
        },
        "single-core entry point",
    );

    // ---- task trait check functions module ----
    assert_section_present(
        &generated,
        quote! { pub fn implements_rtic_task < T : RticTask > () {} },
        "implements_rtic_task check fn",
    );
    assert_section_present(
        &generated,
        quote! { pub fn implements_rtic_idle_task < T : RticIdleTask > () {} },
        "implements_rtic_idle_task check fn",
    );
    assert_section_present(
        &generated,
        quote! { const _ : fn () = || { __rticx_trait_checks :: implements_rtic_idle_task :: < Idle > () ; } ; },
        "idle trait check",
    );
    assert_section_present(
        &generated,
        quote! { static mut IDLE : core :: mem :: MaybeUninit < Idle > = core :: mem :: MaybeUninit :: uninit () ; struct Idle ; },
        "idle task definition",
    );
}

#[test]
fn codegen_expands_multi_core_app() {
    let args = common::multi_core_app_args();
    let module = common::multi_core_app_module();
    let mut app = App::parse(args, module).expect("valid multi-core app");
    let analysis = Analysis::run(&mut app).expect("analysis succeeds");
    let tokens = CodeGen::new(&MockCoreBackend, &app, &analysis).run();
    let generated = tokens.to_string();

    // ---- module shell ----
    assert_section_present(&generated, quote! { pub mod app }, "app module declaration");
    // Two cores share a single PAC path: `use mypac as _ ;` is emitted once at the top.
    assert_section_present(
        &generated,
        quote! { use mypac as _ ; },
        "PAC import statement",
    );

    // ---- rticx traits module ----
    assert_section_present(
        &generated,
        quote! { pub mod rticx_traits },
        "rticx_traits module",
    );
    assert_section_present(&generated, quote! { pub trait RticTask }, "RticTask trait");
    assert_section_present(
        &generated,
        quote! { pub trait RticIdleTask },
        "RticIdleTask trait",
    );
    assert_section_present(
        &generated,
        quote! { pub trait RticMutex },
        "RticMutex trait",
    );

    // ---- core 0 sections ----
    assert_section_present(
        &generated,
        quote! {
            static mut SHARED0 : core :: mem :: MaybeUninit < Shared0 > = core :: mem :: MaybeUninit :: uninit () ;
            # [doc (hidden)]
            static mut __rticx_core0_shared_initialized : bool = false ;
            struct Shared0 { pub counter : u32 , }
        },
        "core0 shared resources definition",
    );
    assert_section_present(
        &generated,
        quote! {
            static mut UART_TASK0 : core :: mem :: MaybeUninit < UartTask0 > = core :: mem :: MaybeUninit :: uninit () ;
            struct UartTask0 ;
        },
        "core0 task static + struct",
    );
    assert_section_present(
        &generated,
        quote! { const _ : fn () = || { __rticx_trait_checks :: implements_rtic_task :: < UartTask0 > () ; } ; },
        "core0 task trait check",
    );
    assert_section_present(
        &generated,
        quote! { impl UartTask0 { pub const fn priority () -> u16 { 2u16 } } },
        "core0 task priority function",
    );
    assert_section_present(
        &generated,
        quote! {
            # [allow (non_snake_case)]
            # [unsafe (no_mangle)]
            unsafe extern "C" fn UART0 () {
                unsafe { (* core :: ptr :: addr_of_mut ! (UART_TASK0)) . assume_init_mut () . exec () } ;
            }
        },
        "core0 hw task to irq binding",
    );
    assert_section_present(
        &generated,
        quote! {
            pub struct __core0_counter_mutex < 'a , const TASK_PRIORITY : u16 > (
                core :: marker :: PhantomData < (& 'a mut () , * const ()) > ,
            ) ;
        },
        "core0 resource proxy struct",
    );
    assert_section_present(
        &generated,
        quote! {
            pub struct TaskInitsCore0 {
                pub uart_task0 : UartTask0 ,
                pub idle0 : Idle0 ,
            }
        },
        "core0 TaskInits struct",
    );
    assert_section_present(
        &generated,
        quote! {
            # [unsafe (no_mangle)]
            fn main () -> ! {
                __rticx_interrupt_free (|| {
                    let (__shared_resources , __task_inits) : (Shared0 , TaskInitsCore0) = init0 () ;
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (SHARED0)) . write (__shared_resources) ;
                        core :: ptr :: write (core :: ptr :: addr_of_mut ! (__rticx_core0_shared_initialized) , true) ;
                    }
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (UART_TASK0)) . write (__task_inits . uart_task0) ;
                        (* core :: ptr :: addr_of_mut ! (IDLE0)) . write (__task_inits . idle0) ;
                    }
                }) ;
                unsafe {
                    (* core :: ptr :: addr_of_mut ! (IDLE0)) . assume_init_mut () . exec () ;
                }
            }
        },
        "core0 entry point",
    );

    // ---- core 1 sections ----
    assert_section_present(
        &generated,
        quote! {
            static mut SHARED1 : core :: mem :: MaybeUninit < Shared1 > = core :: mem :: MaybeUninit :: uninit () ;
            # [doc (hidden)]
            static mut __rticx_core1_shared_initialized : bool = false ;
            struct Shared1 { pub counter : u32 , }
        },
        "core1 shared resources definition",
    );
    assert_section_present(
        &generated,
        quote! {
            static mut UART_TASK1 : core :: mem :: MaybeUninit < UartTask1 > = core :: mem :: MaybeUninit :: uninit () ;
            struct UartTask1 ;
        },
        "core1 task static + struct",
    );
    assert_section_present(
        &generated,
        quote! { const _ : fn () = || { __rticx_trait_checks :: implements_rtic_task :: < UartTask1 > () ; } ; },
        "core1 task trait check",
    );
    assert_section_present(
        &generated,
        quote! { impl UartTask1 { pub const fn priority () -> u16 { 3u16 } } },
        "core1 task priority function",
    );
    assert_section_present(
        &generated,
        quote! {
            # [allow (non_snake_case)]
            # [unsafe (no_mangle)]
            unsafe extern "C" fn UART1 () {
                unsafe { (* core :: ptr :: addr_of_mut ! (UART_TASK1)) . assume_init_mut () . exec () } ;
            }
        },
        "core1 hw task to irq binding",
    );
    assert_section_present(
        &generated,
        quote! {
            pub struct __core1_counter_mutex < 'a , const TASK_PRIORITY : u16 > (
                core :: marker :: PhantomData < (& 'a mut () , * const ()) > ,
            ) ;
        },
        "core1 resource proxy struct",
    );
    // The second entry point uses the `main_1` suffix produced by `MockCoreBackend::entry_name`.
    assert_section_present(
        &generated,
        quote! {
            pub struct TaskInitsCore1 {
                pub uart_task1 : UartTask1 ,
                pub idle1 : Idle1 ,
            }
        },
        "core1 TaskInits struct",
    );
    assert_section_present(
        &generated,
        quote! {
            # [unsafe (no_mangle)]
            fn main_1 () -> ! {
                __rticx_interrupt_free (|| {
                    let (__shared_resources , __task_inits) : (Shared1 , TaskInitsCore1) = init1 () ;
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (SHARED1)) . write (__shared_resources) ;
                        core :: ptr :: write (core :: ptr :: addr_of_mut ! (__rticx_core1_shared_initialized) , true) ;
                    }
                    unsafe {
                        (* core :: ptr :: addr_of_mut ! (UART_TASK1)) . write (__task_inits . uart_task1) ;
                        (* core :: ptr :: addr_of_mut ! (IDLE1)) . write (__task_inits . idle1) ;
                    }
                }) ;
                unsafe {
                    (* core :: ptr :: addr_of_mut ! (IDLE1)) . assume_init_mut () . exec () ;
                }
            }
        },
        "core1 entry point",
    );

    // Both cores' hardware tasks share the RticMutex trait check function and the
    // RticTask trait, but each appears in the trait-checks module exactly once.
    assert_section_present(
        &generated,
        quote! { pub fn implements_rtic_task < T : RticTask > () {} },
        "implements_rtic_task check fn",
    );
    assert_section_present(
        &generated,
        quote! { pub fn implements_rtic_idle_task < T : RticIdleTask > () {} },
        "implements_rtic_idle_task check fn",
    );
}

#[test]
fn resource_proxy_projects_raw_field_pointer_without_mut_shared_ref() {
    use rticx_core::{Analysis, App, AppArgs, CorePassBackend, RticTask, SubAnalysis, SubApp};
    use syn::{Ident, parse_quote};

    struct ExtendingLockBackend;

    impl CorePassBackend for ExtendingLockBackend {
        fn post_init(
            &self,
            _: &AppArgs,
            _: &SubApp,
            _: &SubAnalysis,
        ) -> Option<proc_macro2::TokenStream> {
            None
        }
        fn generate_resource_proxy_lock_impl(
            &self,
            _: &AppArgs,
            _: &SubApp,
            mut incomplete_lock_fn: syn::ImplItemFn,
        ) -> syn::ImplItemFn {
            let tail: syn::Block = parse_quote!({ f(unsafe { &mut *resource_ptr }) });
            incomplete_lock_fn.block.stmts.extend(tail.stmts);
            incomplete_lock_fn
        }
        fn generate_global_definitions(
            &self,
            _: &AppArgs,
            _: &SubApp,
            _: &SubAnalysis,
        ) -> Option<proc_macro2::TokenStream> {
            None
        }
        fn wrap_task_execution(
            &self,
            _: &RticTask,
            dispatch: proc_macro2::TokenStream,
        ) -> Option<proc_macro2::TokenStream> {
            Some(dispatch)
        }
        fn entry_name(&self, _: u32) -> Ident {
            syn::parse_quote!(main)
        }
        fn populate_idle_loop(&self) -> Option<proc_macro2::TokenStream> {
            None
        }
        fn generate_interrupt_free_fn(&self, mut f: syn::ItemFn) -> syn::ItemFn {
            f.block = parse_quote!({ f() });
            f
        }
        fn pre_codegen_validation(&self, _: &App, _: &Analysis) -> syn::Result<()> {
            Ok(())
        }
        fn generate_enable_global_interrupts(&self) -> Option<proc_macro2::TokenStream> {
            None
        }
    }

    let args = common::single_core_app_args();
    let module: syn::ItemMod = parse_quote! {
        mod app {
            #[shared]
            struct Shared {
                pub counter: u32,
            }
            #[init]
            fn init() -> (Shared, TaskInits) { loop {} }
            #[task(binds = UART, priority = 2, shared = [counter])]
            struct UartTask;
        }
    };
    let mut app = App::parse(args, module).expect("valid app");
    let analysis = Analysis::run(&mut app).expect("analysis succeeds");
    let generated = CodeGen::new(&ExtendingLockBackend, &app, &analysis)
        .run()
        .to_string();

    assert_section_present(
        &generated,
        quote! {
            let resource_ptr : * mut Self :: ResourceType = unsafe {
                let __shared_ptr = core :: ptr :: addr_of_mut ! (SHARED) . cast :: < Shared > () ;
                core :: ptr :: addr_of_mut ! ((* __shared_ptr) . counter)
            } ;
        },
        "raw field pointer projection in resource proxy lock",
    );
    assert!(
        !generated.contains("SHARED . assume_init_mut"),
        "lock() must not create &mut Shared via SHARED.assume_init_mut():\n{generated}"
    );
}
