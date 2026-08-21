// `scripts/install.sh` is bundled into the Worker as text so the installer is
// served from the same deploy as the service it points at — a drifting pair of
// those two is exactly how you hand somebody a code the service will not take.
declare module "*.sh" {
  const contents: string;
  export default contents;
}
