# Firebase Security Rules Tests

Standalone test suite verifying `firestore.rules` against the local Firebase Emulators.

## Usage

Install dependencies inside this package (not the repo root):

```bash
npm --prefix firebase/rules-tests install
```

Run the rules tests against the Firestore emulator:

```bash
firebase emulators:exec --only firestore "npm --prefix firebase/rules-tests test"
```
