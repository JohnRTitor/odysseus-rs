// Tailwind content source for the shadcn component crates (T0433/A1).
//
// The component crates emit their utility class strings from *their* sources,
// which `tailwind.css`'s `@source "../src/**/*.rs"` cannot see. Without this
// file the build succeeds and the login page arrives unstyled: Tailwind emits
// no declarations for classes it never saw. The strings below are copied from
// the pinned 0.6.x crates' `src/default.rs` files; when the versions in
// `Cargo.toml` change, this list must be re-copied and the CSS assertion in
// `crates/web/tests/ui_shell.rs` will catch a stale list.
//
// This file is not compiled — it is valid Rust only so editors and `rustfmt`
// can read it. It exists solely as a Tailwind scanner input.

// leptos-shadcn-button 0.9.0
const _: &str = "inline-flex items-center justify-center whitespace-nowrap rounded-md text-sm font-medium ring-offset-background transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:pointer-events-none disabled:opacity-50";
const _: &str = "bg-primary text-primary-foreground hover:bg-primary/90";
const _: &str = "bg-destructive text-destructive-foreground hover:bg-destructive/90";
const _: &str = "border border-input bg-background hover:bg-accent hover:text-accent-foreground";
const _: &str = "bg-secondary text-secondary-foreground hover:bg-secondary/80";
const _: &str = "hover:bg-accent hover:text-accent-foreground";
const _: &str = "text-primary underline-offset-4 hover:underline";
const _: &str = "h-10 px-4 py-2";
const _: &str = "h-9 rounded-md px-3";
const _: &str = "h-11 rounded-md px-8";
const _: &str = "h-10 w-10";

// leptos-shadcn-input 0.9.0
const _: &str = "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background file:border-0 file:bg-transparent file:text-sm file:font-medium placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50";
const _: &str = "border-destructive focus-visible:ring-destructive";
const _: &str = "text-sm text-destructive";

// leptos-shadcn-label 0.9.0
const _: &str = "text-sm font-medium leading-none peer-disabled:cursor-not-allowed peer-disabled:opacity-70";

// leptos-shadcn-card 0.9.0
const _: &str = "rounded-lg border bg-card text-card-foreground shadow-sm";
const _: &str = "flex flex-col space-y-1.5 p-6";
const _: &str = "text-2xl font-semibold leading-none tracking-tight";
const _: &str = "text-sm text-muted-foreground";
const _: &str = "p-6 pt-0";
const _: &str = "flex items-center p-6 pt-0";

// leptos-shadcn-checkbox 0.9.0
const _: &str = "h-4 w-4 shrink-0 rounded-sm border border-primary ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50 data-[state=checked]:bg-primary data-[state=checked]:text-primary-foreground";
