export function areExperimentalFeaturesEnabled(): boolean {
	return process.env.VANORA_EXPERIMENTAL === "1";
}
