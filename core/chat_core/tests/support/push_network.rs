// M7 push handles between real cores: the own-device sync harness, with one in-memory push
// proxy every core reaches.
include!("mailbox_network.rs");
include!("push_proxy.rs");
