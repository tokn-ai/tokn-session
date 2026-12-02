# Tokn viewer connection

Native clients use this crate to open the existing HTTP and event API through
an OpenSSH connection. One verified SSH connection bootstraps the remote
service and forwards the API to a private local Unix socket. Closing the
connection closes only that tunnel. The remote service owns the agent runtimes.
