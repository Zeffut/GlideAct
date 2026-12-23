// Every page reports what was really done to it: the bench checks that, not
// what the agent says.
const etat = {};
function note(k, v) {
  etat[k] = v;
  fetch("/etat", { method: "POST", body: JSON.stringify({ [k]: v }) });
}
